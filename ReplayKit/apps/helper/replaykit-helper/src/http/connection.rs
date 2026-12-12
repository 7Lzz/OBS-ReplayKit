// per-connection HTTP/1.1 request parsing, host/origin gate, and dispatch loop: read one request, dispatch it, and keep the socket open only for /file/ range requests so a video element's next range request reuses it instead of paying a fresh TCP handshake per chunk
use crate::config;
use crate::http::request::{HttpRequest, RouteRequest};
use crate::http::response;
use crate::http::routes_core;
use crate::log;
use crate::state::constants;
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub const AUDIO_UPLOAD_PATH: &str = crate::editor::audio_imports::UPLOAD_PATH;
pub const MEDIA_UPLOAD_PATH: &str = crate::editor::media_imports::UPLOAD_PATH;

fn apply_deadline_timeout(stream: &TcpStream, base: Duration, deadline: Instant) -> io::Result<()> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP request deadline exceeded."));
    }
    let _ = stream.set_read_timeout(Some(base.min(rem)));
    Ok(())
}

fn read_header_line(
    reader: &mut BufReader<TcpStream>,
    base_timeout: Duration,
    deadline: Instant,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() <= 8192 {
        if reader.buffer().is_empty() {
            apply_deadline_timeout(reader.get_ref(), base_timeout, deadline)?;
        }
        let n = reader.read(&mut byte)?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Incomplete HTTP header."));
        }
        let b = byte[0];
        if b == b'\r' {
            if reader.buffer().is_empty() {
                apply_deadline_timeout(reader.get_ref(), base_timeout, deadline)?;
            }
            let n2 = reader.read(&mut byte)?;
            if n2 == 0 || byte[0] != b'\n' {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP line ending."));
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        if (b < 32 && b != b'\t') || b > 126 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP header character."));
        }
        buf.push(b);
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP header line too long."))
}

// returns Ok(None) on a closed connection or a request rejected early, which the caller treats as "stop reading this connection"
pub fn read_http_request(
    writer: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
) -> io::Result<Option<HttpRequest>> {
    read_http_request_with_deadline(
        writer,
        reader,
        Duration::from_secs(5),
        Instant::now() + Duration::from_secs(10),
    )
}

fn read_http_request_with_deadline(
    writer: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    base_timeout: Duration,
    deadline: Instant,
) -> io::Result<Option<HttpRequest>> {
    let Some(request_line) = read_header_line(reader, base_timeout, deadline)? else {
        return Ok(None);
    };
    if request_line.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.split(' ').collect();
    if parts.len() != 3
        || (parts[2] != "HTTP/1.1" && parts[2] != "HTTP/1.0")
        || !parts[1].starts_with('/')
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP request line."));
    }
    let method = parts[0].to_ascii_uppercase();
    let raw_path = parts[1];

    let mut headers = HashMap::new();
    let mut header_bytes = request_line.len() + 2;
    loop {
        let Some(line) = read_header_line(reader, base_timeout, deadline)? else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Incomplete HTTP headers."));
        };
        if line.is_empty() {
            break;
        }
        header_bytes += line.len() + 2;
        if header_bytes > 32768 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP headers too large."));
        }
        let Some(idx) = line.find(':') else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP header."));
        };
        if idx == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP header."));
        }
        let k = line[..idx].trim().to_ascii_lowercase();
        let v = line[idx + 1..].trim().to_string();
        if headers.contains_key(&k) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Duplicate HTTP header."));
        }
        headers.insert(k, v);
    }

    if headers.contains_key("transfer-encoding") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Transfer-Encoding is not supported.",
        ));
    }

    let (path, query_str) = match raw_path.find('?') {
        Some(q) => (&raw_path[..q], &raw_path[q + 1..]),
        None => (raw_path, ""),
    };
    // a file sent by the editor is far past what a body may hold in memory, so its route reads it off the wire itself and sets its own limit
    let upload = method == "POST" && (path == AUDIO_UPLOAD_PATH || path == MEDIA_UPLOAD_PATH);

    let mut body_len: i64 = 0;
    if let Some(cl_str) = headers.get("content-length") {
        match cl_str.parse::<i64>() {
            Ok(v) if v >= 0 => body_len = v,
            _ => {
                response::send_plain(writer, 400, "Invalid Content-Length");
                return Ok(None);
            }
        }
        if body_len > 1024 * 1024 && !upload {
            response::send_plain(writer, 413, "Request body too large");
            return Ok(None);
        }
    }

    let mut body = String::new();
    if body_len > 0 && !upload {
        let mut buf = vec![0u8; body_len as usize];
        let mut read = 0usize;
        while read < buf.len() {
            if reader.buffer().is_empty() {
                apply_deadline_timeout(reader.get_ref(), base_timeout, deadline)?;
            }
            let n = reader.read(&mut buf[read..])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete HTTP body."));
            }
            read += n;
        }
        body = String::from_utf8(buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 body."))?;
    }

    let mut query = HashMap::new();
    if !query_str.is_empty() {
        for pair in query_str.split('&') {
            if pair.is_empty() {
                continue;
            }
            if let Some(eq) = pair.find('=') {
                let k = urlencoding::decode(&pair[..eq])
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| pair[..eq].to_string());
                let v = urlencoding::decode(&pair[eq + 1..])
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| pair[eq + 1..].to_string());
                query.insert(k, v);
            } else {
                let k = urlencoding::decode(pair)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| pair.to_string());
                query.insert(k, String::new());
            }
        }
    }

    Ok(Some(HttpRequest {
        method,
        path: path.to_string(),
        query,
        headers,
        body,
        upload_length: if upload { body_len } else { -1 },
        upload_reader: None,
    }))
}

// moves the body of an upload from the wire into a writer; the length it announced is what is taken, and a body that ends short is an error
pub fn copy_upload_body<W: Write>(req: &mut HttpRequest, dest: &mut W) -> io::Result<()> {
    let reader = req
        .upload_reader
        .as_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing upload reader"))?;
    let mut left = req.upload_length.max(0) as u64;
    let mut buf = [0u8; 65536];
    while left > 0 {
        let want = (buf.len() as u64).min(left) as usize;
        let n = reader.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete upload."));
        }
        dest.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

pub fn trusted_origin_for_port(origin: &str, port: u16) -> bool {
    let a = format!("http://{}:{port}", constants::HOST_ADDR);
    let b = format!("http://localhost:{port}");
    origin.eq_ignore_ascii_case(&a) || origin.eq_ignore_ascii_case(&b)
}

pub fn trusted_origin(origin: &str) -> bool {
    trusted_origin_for_port(origin, crate::http::server::bound_port())
}

fn origin_from_referer(referer: &str) -> Option<String> {
    let (scheme, rest) = if referer.len() >= 8 && referer[..8].eq_ignore_ascii_case("https://") {
        ("https", &referer[8..])
    } else if referer.len() >= 7 && referer[..7].eq_ignore_ascii_case("http://") {
        ("http", &referer[7..])
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

// same-site is refused: for an IP address the site ignores the port, so a page served from any other local port is same-site and, through an image or a link with its referrer hidden, sends no origin to check
pub fn test_settings_origin_for_port(req: &HttpRequest, port: u16) -> bool {
    if let Some(site) = req.header("sec-fetch-site")
        && !site.eq_ignore_ascii_case("same-origin")
        && !site.eq_ignore_ascii_case("none")
    {
        return false;
    }
    if let Some(origin) = req.header("origin") {
        return trusted_origin_for_port(origin, port);
    }
    if let Some(referer) = req.header("referer") {
        return origin_from_referer(referer).is_some_and(|o| trusted_origin_for_port(&o, port));
    }
    true
}

// every route is gated here on host and origin, so no route checks them again
pub fn check_host_and_origin(req: &HttpRequest, port: u16) -> bool {
    let Some(host) = req.header("host") else {
        return false;
    };
    let h1 = format!("{}:{port}", constants::HOST_ADDR);
    let h2 = format!("localhost:{port}");
    // require :port on Host; allow bare 127.0.0.1/localhost only when paired with a matching trusted Origin (e.g. an older plugin mid-update)
    let bare_with_origin = (host.eq_ignore_ascii_case(constants::HOST_ADDR)
        || host.eq_ignore_ascii_case("localhost"))
        && req
            .header("origin")
            .is_some_and(|o| trusted_origin_for_port(o, port));
    let host_ok = host.eq_ignore_ascii_case(&h1)
        || host.eq_ignore_ascii_case(&h2)
        || bare_with_origin;
    host_ok && test_settings_origin_for_port(req, port)
}

pub fn dispatch_request(stream: &mut TcpStream, req: &mut HttpRequest, port: u16) -> bool {
    config::load_config();
    if !check_host_and_origin(req, port) {
        response::send_plain(stream, 403, "Untrusted request origin or host.");
        return false;
    }
    if req.method == "OPTIONS" {
        let h = response::no_store_headers(&[]);
        response::send_bytes(stream, 204, "No Content", &h, &[]);
        return false;
    }
    let mut r = RouteRequest { stream, req };
    if let Some(keep_alive) = routes_core::dispatch_all(&mut r) {
        return keep_alive;
    }
    response::send_plain(stream, 404, "Not found");
    false
}

pub fn handle_connection(stream: TcpStream, port: u16) {
    handle_connection_lane(stream, port, false);
}

pub fn handle_connection_lane(stream: TcpStream, port: u16, is_stream_lane: bool) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    // a write that stalls (client not draining its receive window) blocks this connection's worker thread for the full timeout -- nothing on localhost legitimately needs anywhere near that long, and a stuck client shouldn't tie up a worker slot repeatedly
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(8192, stream);
    // high-frequency GETs (thumbnails, polls, ranged /file/) reuse one socket instead of paying a fresh TCP handshake per request; capped so idle sockets never pin a worker
    const MAX_KEEP_ALIVE_REQUESTS: u32 = 32;
    let mut kept_alive = false;
    let mut served: u32 = 0;

    loop {
        let base_timeout = if kept_alive {
            // matches Keep-Alive: timeout=2 advertised in response.rs
            Duration::from_secs(2)
        } else {
            Duration::from_secs(5)
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let req = match read_http_request_with_deadline(&mut writer, &mut reader, base_timeout, deadline) {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                // a kept-alive socket that stays quiet past its short read timeout is the normal end of it, not an error
                if !kept_alive {
                    log::write(&format!("connection error: {e}"));
                }
                break;
            }
        };
        let mut req = req;
        let is_stream_route = req.path == "/events" || req.path == "/program-preview.mjpg";
        if is_stream_route {
            if req.method != "GET" {
                response::send_plain(&mut writer, 405, "GET required");
                break;
            }
            if !is_stream_lane {
                crate::http::server::spawn_stream_request(writer, req, port);
                break;
            }
        }
        // long-running synchronous renders run on their own bounded lane so main_pool stays responsive for status/UI/IPC traffic
        if req.path == "/trim" && req.method == "POST" && !is_stream_lane {
            crate::http::server::spawn_render_request(writer, req, port);
            break;
        }
        let is_upload = req.upload_length >= 0;
        if is_upload {
            let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(5)));
            req.upload_reader = Some(reader);
            let _ = dispatch_request(&mut writer, &mut req, port);
            break;
        }
        let keep_alive = dispatch_request(&mut writer, &mut req, port);
        served += 1;
        if !keep_alive || served >= MAX_KEEP_ALIVE_REQUESTS {
            break;
        }
        // the next request is read through the same reader, so one already held by its read-ahead is not missed
        kept_alive = true;
    }
}
