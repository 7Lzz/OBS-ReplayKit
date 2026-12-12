// the port the running helper listens on: the main port unless windows set it aside or another program holds it, so the helper writes the port it bound and its pid into the temp folder and every other program reads it from there
use crate::values::{
    HELPER_ENDPOINT_FALLBACK_PORTS, HELPER_ENDPOINT_HOST, HELPER_ENDPOINT_PORT,
    TEMP_LAYOUT_HELPER_PORT_FILE,
};
use crate::windows_env;
use std::path::PathBuf;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};

const AF_INET: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub pid: u32,
}

pub fn port_file() -> PathBuf {
    windows_env::temp_root().join(TEMP_LAYOUT_HELPER_PORT_FILE)
}

// the main port first and 0 last, which lets windows hand out any port that is free
pub fn candidate_ports() -> Vec<u16> {
    let mut ports = vec![HELPER_ENDPOINT_PORT as u16];
    ports.extend(HELPER_ENDPOINT_FALLBACK_PORTS);
    ports.push(0);
    ports
}

pub fn format_endpoint(endpoint: Endpoint) -> String {
    format!("{} {}", endpoint.port, endpoint.pid)
}

// exactly a port and a pid, so a file cut short while it was written never reads as a port
pub fn parse_endpoint(text: &str) -> Option<Endpoint> {
    let mut parts = text.split_whitespace();
    let port = parts.next()?.parse::<u16>().ok().filter(|p| *p != 0)?;
    let pid = parts.next()?.parse::<u32>().ok().filter(|p| *p != 0)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Endpoint { port, pid })
}

// the pid that listens on the port on ipv4 loopback or any address, read from the tcp table of windows
pub fn listener_pid(port: u16) -> Option<u32> {
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(None, &mut size, false, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0) };
    if size == 0 {
        return None;
    }
    // a u32 buffer keeps the table aligned for its rows, with room for rows added between the two calls
    let mut buf = vec![0u32; (size as usize).div_ceil(4) + 64];
    size = (buf.len() * 4) as u32;
    let rc = unsafe {
        GetExtendedTcpTable(Some(buf.as_mut_ptr().cast()), &mut size, false, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0)
    };
    if rc != 0 {
        return None;
    }
    let table = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    let count = unsafe { (*table).dwNumEntries } as usize;
    let needed = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table) + count * std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    if needed > buf.len() * 4 {
        return None;
    }
    let rows = unsafe { std::slice::from_raw_parts(std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>(), count) };
    // the port sits in network byte order in the low two bytes
    rows.iter()
        .find(|row| u16::from_be(row.dwLocalPort as u16) == port)
        .map(|row| row.dwOwningPid)
}

// the port of the file only while the process that wrote it still listens there; a stale file, or a fallback port another program took since, gives the main port, which is also where an older helper listens
pub fn resolve_port(file_text: Option<&str>, listener: impl Fn(u16) -> Option<u32>) -> u16 {
    file_text
        .and_then(parse_endpoint)
        .filter(|e| listener(e.port) == Some(e.pid))
        .map(|e| e.port)
        .unwrap_or(HELPER_ENDPOINT_PORT as u16)
}

pub fn current_port() -> u16 {
    let text = std::fs::read_to_string(port_file()).ok();
    resolve_port(text.as_deref(), listener_pid)
}

pub fn origin(port: u16) -> String {
    format!("http://{HELPER_ENDPOINT_HOST}:{port}")
}

pub fn write_endpoint(endpoint: Endpoint) -> std::io::Result<()> {
    let path = port_file();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format_endpoint(endpoint))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: u16 = HELPER_ENDPOINT_PORT as u16;

    #[test]
    fn tries_the_main_port_then_the_fallbacks_then_any() {
        let ports = candidate_ports();
        assert_eq!(ports.first(), Some(&MAIN));
        assert_eq!(ports.last(), Some(&0));
        assert_eq!(&ports[1..ports.len() - 1], &HELPER_ENDPOINT_FALLBACK_PORTS);
        assert!(!HELPER_ENDPOINT_FALLBACK_PORTS.contains(&MAIN));
    }

    #[test]
    fn reads_only_a_whole_endpoint() {
        let e = Endpoint { port: 28767, pid: 4242 };
        assert_eq!(parse_endpoint(&format_endpoint(e)), Some(e));
        assert_eq!(parse_endpoint("28767 4242\r\n"), Some(e));
        assert_eq!(parse_endpoint("28767"), None);
        assert_eq!(parse_endpoint("2876"), None);
        assert_eq!(parse_endpoint("0 4242"), None);
        assert_eq!(parse_endpoint("28767 0"), None);
        assert_eq!(parse_endpoint("70000 4242"), None);
        assert_eq!(parse_endpoint("28767 4242 1"), None);
        assert_eq!(parse_endpoint(""), None);
    }

    #[test]
    fn trusts_the_file_only_while_its_writer_listens() {
        let file = Some("28767 4242");
        assert_eq!(resolve_port(file, |p| (p == 28767).then_some(4242)), 28767);
        // the helper is gone and another program took its port
        assert_eq!(resolve_port(file, |p| (p == 28767).then_some(999)), MAIN);
        // the helper is gone and nothing listens there
        assert_eq!(resolve_port(file, |_| None), MAIN);
        assert_eq!(resolve_port(None, |_| Some(4242)), MAIN);
        assert_eq!(resolve_port(Some("garbage"), |_| Some(4242)), MAIN);
    }

    #[test]
    fn finds_the_listener_of_a_bound_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(listener_pid(port), Some(std::process::id()));
        drop(listener);
        assert_eq!(listener_pid(port), None);
    }
}
