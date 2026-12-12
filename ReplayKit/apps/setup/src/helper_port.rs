// reserves the helper port for replaykit: hyper-v (wsl, docker, windows sandbox, vms) sets aside blocks of the dynamic port range when it starts, and a block that covers the port refuses the helper with access denied; a port an administrator excluded is never handed out that way and stays bindable for programs
use replaykit_shared::values::HELPER_ENDPOINT_PORT;
use replaykit_shared::windows_env;
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
};
use windows::core::PCWSTR;

const CREATE_NO_WINDOW: u32 = 0x08000000;
// the service that holds the ranges hyper-v set aside; stopping it gives them back until it starts again
const NAT_SERVICE: &str = "winnat";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcludedRange {
    pub start: u16,
    pub end: u16,
    pub administered: bool,
}

impl ExcludedRange {
    fn covers(&self, port: u16) -> bool {
        self.start <= port && port <= self.end
    }
}

fn helper_port() -> u16 {
    HELPER_ENDPOINT_PORT as u16
}

// the rows of netsh show excludedportrange: two numbers and a star on ranges an administrator added; the headings are translated by windows, the rows never are
pub fn parse_excluded_ranges(text: &str) -> Vec<ExcludedRange> {
    let mut ranges = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 || parts.len() > 3 || (parts.len() == 3 && parts[2] != "*") {
            continue;
        }
        let (Ok(start), Ok(end)) = (parts[0].parse::<u16>(), parts[1].parse::<u16>()) else {
            continue;
        };
        if start > end {
            continue;
        }
        ranges.push(ExcludedRange { start, end, administered: parts.len() == 3 });
    }
    ranges
}

// netsh hidden with a 15 s limit; None when it could not run, ran out of time or failed
fn run_netsh(args: &[&str], log: &mut dyn FnMut(&str)) -> Option<String> {
    let joined = args.join(" ");
    let mut child = match Command::new(windows_env::system_netsh())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log(&format!("warn: netsh {joined} could not start: {e}"));
            return None;
        }
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_h = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe {
            let _ = io::Read::read_to_end(&mut s, &mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_h = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = io::Read::read_to_end(&mut s, &mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                log(&format!("warn: netsh {joined} timed out"));
                return None;
            }
            Err(e) => {
                log(&format!("warn: netsh {joined} failed: {e}"));
                return None;
            }
        }
    };
    let stdout = out_h.join().unwrap_or_default();
    let stderr = err_h.join().unwrap_or_default();
    if !status.success() {
        let said = format!("{} {}", stdout.trim(), stderr.trim());
        log(&format!(
            "warn: netsh {joined} exited with {}: {}",
            status.code().unwrap_or(-1),
            said.trim()
        ));
        return None;
    }
    Some(stdout)
}

fn excluded_ranges(log: &mut dyn FnMut(&str)) -> Option<Vec<ExcludedRange>> {
    run_netsh(&["int", "ipv4", "show", "excludedportrange", "protocol=tcp"], log)
        .map(|text| parse_excluded_ranges(&text))
}

fn exclusion_args(verb: &str, port: u16) -> Vec<String> {
    vec![
        "int".into(),
        "ipv4".into(),
        verb.into(),
        "excludedportrange".into(),
        "protocol=tcp".into(),
        format!("startport={port}"),
        "numberofports=1".into(),
        "store=persistent".into(),
    ]
}

fn run_exclusion(verb: &str, port: u16, log: &mut dyn FnMut(&str)) -> bool {
    let args = exclusion_args(verb, port);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_netsh(&refs, log).is_some()
}

struct ServiceHandle(SC_HANDLE);

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn open_nat_service(access: u32) -> Option<(ServiceHandle, ServiceHandle)> {
    let scm = ServiceHandle(unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }.ok()?);
    let name: Vec<u16> = NAT_SERVICE.encode_utf16().chain(std::iter::once(0)).collect();
    let svc = ServiceHandle(unsafe { OpenServiceW(scm.0, PCWSTR(name.as_ptr()), access) }.ok()?);
    Some((scm, svc))
}

fn service_state(svc: SC_HANDLE) -> Option<u32> {
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(svc, &mut status) }.ok()?;
    Some(status.dwCurrentState.0)
}

fn wait_for_state(svc: SC_HANDLE, wanted: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if service_state(svc) == Some(wanted) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

// Some(true) when the service was running and is stopped now, Some(false) when it was not running, None when it would not stop
fn stop_nat_service(log: &mut dyn FnMut(&str)) -> Option<bool> {
    let Some((_scm, svc)) = open_nat_service(SERVICE_QUERY_STATUS | SERVICE_STOP | SERVICE_START)
    else {
        log(&format!("warn: the {NAT_SERVICE} service could not be opened: {}", io::Error::last_os_error()));
        return None;
    };
    if service_state(svc.0) == Some(SERVICE_STOPPED.0) {
        return Some(false);
    }
    let mut status = SERVICE_STATUS::default();
    if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) }.is_err() {
        log(&format!("warn: the {NAT_SERVICE} service would not stop: {}", io::Error::last_os_error()));
        return None;
    }
    if !wait_for_state(svc.0, SERVICE_STOPPED.0) {
        log(&format!("warn: the {NAT_SERVICE} service did not stop in time"));
        return None;
    }
    Some(true)
}

// hyper-v can start the service again by itself the moment it needs it, which counts as started
fn start_nat_service(log: &mut dyn FnMut(&str)) {
    const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
    let Some((_scm, svc)) = open_nat_service(SERVICE_QUERY_STATUS | SERVICE_START) else {
        log(&format!("warn: the {NAT_SERVICE} service could not be opened to start it again: {}", io::Error::last_os_error()));
        return;
    };
    if unsafe { StartServiceW(svc.0, None) }.is_err() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING) {
            log(&format!("warn: the {NAT_SERVICE} service did not start again: {err}"));
            return;
        }
    }
    if !wait_for_state(svc.0, SERVICE_RUNNING.0) {
        log(&format!("warn: the {NAT_SERVICE} service did not reach running again"));
        return;
    }
    log(&format!("the {NAT_SERVICE} service is running again"));
}

// adds the exclusion for the helper port; when hyper-v already holds it the service that keeps those ranges is stopped for the moment of the add and started again, so hyper-v takes its ranges somewhere else
pub fn reserve(log: &mut dyn FnMut(&str)) -> bool {
    let port = helper_port();
    let Some(ranges) = excluded_ranges(log) else {
        return false;
    };
    if ranges.iter().any(|r| r.administered && r.covers(port)) {
        log(&format!("helper port {port} is already reserved"));
        return true;
    }
    // windows refuses to reserve a port something listens on, so the add is not tried and the helper falls back to another port until the next install or update
    if let Some(pid) = replaykit_shared::helper_endpoint::listener_pid(port) {
        log(&format!("warn: helper port {port} is in use by pid {pid}, so it is not reserved this time"));
        return false;
    }
    let held = ranges.iter().find(|r| !r.administered && r.covers(port)).copied();
    let restart_nat = match held {
        None => false,
        Some(r) => {
            log(&format!(
                "helper port {port} is inside the range {}-{} windows set aside for hyper-v, stopping {NAT_SERVICE} for the reservation",
                r.start, r.end
            ));
            match stop_nat_service(log) {
                Some(stopped) => stopped,
                None => return false,
            }
        }
    };
    let added = run_exclusion("add", port, log);
    if restart_nat {
        start_nat_service(log);
    }
    if !added {
        return false;
    }
    let reserved = excluded_ranges(log)
        .is_some_and(|now| now.iter().any(|r| r.administered && r.covers(port)));
    if reserved {
        log(&format!("helper port {port} reserved for replaykit"));
    } else {
        log(&format!("warn: helper port {port} is not in the reserved ranges after the add"));
    }
    reserved
}

// only the one-port range reserve adds is taken away; a wider range that covers the port was set by someone else
pub fn release(log: &mut dyn FnMut(&str)) -> bool {
    let port = helper_port();
    let Some(ranges) = excluded_ranges(log) else {
        return false;
    };
    let ours = ExcludedRange { start: port, end: port, administered: true };
    if !ranges.contains(&ours) {
        log(&format!("helper port {port} has no reservation of replaykit to remove"));
        return true;
    }
    if !run_exclusion("delete", port, log) {
        return false;
    }
    log(&format!("helper port {port} reservation removed"));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_system_and_administered_rows() {
        let text = "\r\nProtocol tcp Port Exclusion Ranges\r\n\r\nStart Port    End Port\r\n----------    --------\r\n      1692        1791\r\n      8748        8847\r\n     50000       50059     *\r\n\r\n* - Administered port exclusions.\r\n";
        let ranges = parse_excluded_ranges(text);
        assert_eq!(
            ranges,
            vec![
                ExcludedRange { start: 1692, end: 1791, administered: false },
                ExcludedRange { start: 8748, end: 8847, administered: false },
                ExcludedRange { start: 50000, end: 50059, administered: true },
            ]
        );
        assert!(ranges[1].covers(8767));
        assert!(!ranges[0].covers(8767));
    }

    #[test]
    fn ignores_headings_in_any_language_and_bad_rows() {
        let text = "Protokoll tcp Portausschlussbereiche\nStartport    Endport\n  9000  8000\n  70000 70001\n  8767  8767  x\n  8767  8767  *\n";
        assert_eq!(
            parse_excluded_ranges(text),
            vec![ExcludedRange { start: 8767, end: 8767, administered: true }]
        );
    }

    #[test]
    fn exclusion_names_one_persistent_port() {
        assert_eq!(
            exclusion_args("add", 8767).join(" "),
            "int ipv4 add excludedportrange protocol=tcp startport=8767 numberofports=1 store=persistent"
        );
    }
}
