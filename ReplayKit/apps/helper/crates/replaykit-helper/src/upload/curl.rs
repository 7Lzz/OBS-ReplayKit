// shared curl.exe runner for Streamable API calls with timeout and cancellation
use crate::locales;
use crate::shared::windows_env;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DEFAULT_DEADLINE_SECS: u64 = 120;

#[derive(Clone, Debug)]
pub struct CurlResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug)]
pub enum CurlError {
    Cancelled,
    Timeout(String),
    Io(String),
}

impl std::fmt::Display for CurlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CurlError::Cancelled => write!(f, "Cancelled"),
            CurlError::Timeout(m) => write!(f, "{m}"),
            CurlError::Io(m) => write!(f, "{m}"),
        }
    }
}

pub fn run(args: &[&str]) -> Result<CurlResult, CurlError> {
    let never = Arc::new(AtomicBool::new(false));
    run_cancellable(args, &never)
}

pub fn run_cancellable(args: &[&str], cancel: &Arc<AtomicBool>) -> Result<CurlResult, CurlError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CurlError::Cancelled);
    }
    let mut child = Command::new(windows_env::system_curl())
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CurlError::Io(format!("curl.exe did not start: {e}")))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + Duration::from_secs(DEFAULT_DEADLINE_SECS);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(CurlError::Cancelled);
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().map_err(|e| CurlError::Io(e.to_string()))?;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(CurlError::Io(e.to_string()));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if cancel.load(Ordering::Relaxed) {
        return Err(CurlError::Cancelled);
    }
    if timed_out {
        return Err(CurlError::Timeout(locales::message(
            "share.networkWorkerExceededItsTimeLimit",
            &[],
        )));
    }
    Ok(CurlResult {
        exit_code: status.code().unwrap_or(-1),
        stdout,
        stderr,
    })
}
