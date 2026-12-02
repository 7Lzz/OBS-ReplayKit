// drop obs power requests so windows idle monitor/system sleep can still run
use regex::Regex;
use replaykit_shared::values::{SLEEP_OVERRIDE_PROCESS, SLEEP_OVERRIDE_REQUESTS};
use replaykit_shared::windows_env;
use std::collections::HashSet;
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x08000000;

// runs powercfg hidden with a 10 s timeout; None when it could not start or timed out
fn run_powercfg(args: &[&str], mut log: Option<&mut dyn FnMut(&str)>) -> Option<(i32, String, String)> {
    let joined = args.join(" ");
    let mut child = match Command::new(windows_env::system_powercfg())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            if let Some(ref mut l) = log {
                l(&format!("warn: powercfg {joined} failed: {e}"));
            }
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

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(ref mut l) = log {
                        l(&format!("warn: powercfg {joined} failed: timed out"));
                    }
                    return None;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                if let Some(ref mut l) = log {
                    l(&format!("warn: powercfg {joined} failed: {e}"));
                }
                return None;
            }
        }
    };

    let stdout = out_h.join().unwrap_or_default();
    let stderr = err_h.join().unwrap_or_default();
    Some((status.code().unwrap_or(-1), stdout, stderr))
}

fn installed_request_flags() -> HashSet<&'static str> {
    let mut flags = HashSet::new();
    let Some((exit_code, stdout, _)) = run_powercfg(&["/requestsoverride"], None) else {
        return flags;
    };
    if exit_code != 0 {
        return flags;
    }
    let obs_lower = SLEEP_OVERRIDE_PROCESS.to_ascii_lowercase();
    for raw_line in stdout.lines() {
        let stripped = raw_line.trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.to_ascii_lowercase().starts_with(&obs_lower) {
            let tail = &stripped[SLEEP_OVERRIDE_PROCESS.len()..];
            for &flag in SLEEP_OVERRIDE_REQUESTS {
                let pat = format!(r"(?i)\b{}\b", regex::escape(flag));
                if let Ok(re) = Regex::new(&pat)
                    && re.is_match(tail)
                {
                    flags.insert(flag);
                }
            }
        }
    }
    flags
}

// true iff all replaykit-managed obs power request overrides are already in place.
pub fn is_sleep_override_installed() -> bool {
    let installed = installed_request_flags();
    SLEEP_OVERRIDE_REQUESTS
        .iter()
        .all(|flag| installed.contains(flag))
}

// ignore obs display/system/awaymode requests so windows sleep timers still work.
pub fn install_sleep_override(log: &mut dyn FnMut(&str)) -> bool {
    if is_sleep_override_installed() {
        log(&format!(
            "sleep override already in place ({SLEEP_OVERRIDE_PROCESS} -> {})",
            SLEEP_OVERRIDE_REQUESTS.join("/")
        ));
        return true;
    }

    let mut args = vec!["/requestsoverride", "PROCESS", SLEEP_OVERRIDE_PROCESS];
    args.extend_from_slice(SLEEP_OVERRIDE_REQUESTS);
    let Some((exit_code, stdout, stderr)) = run_powercfg(&args, Some(log)) else {
        return false;
    };
    if exit_code != 0 {
        let message = if !stderr.is_empty() { &stderr } else { &stdout };
        let err_line = if message.trim().is_empty() {
            format!("exit {exit_code}")
        } else {
            message.trim().lines().next().unwrap_or("").to_string()
        };
        log(&format!("warn: powercfg /requestsoverride failed: {err_line}"));
        return false;
    }

    log(&format!(
        "sleep override installed ({SLEEP_OVERRIDE_PROCESS} -> {} requests ignored)",
        SLEEP_OVERRIDE_REQUESTS.join("/")
    ));
    log("Windows monitor and PC sleep timers can now run while OBS/ReplayKit is active.");
    true
}

// drop the override entry. powercfg /requestsoverride process <exe> with no request-type flags after the exe name removes the entry entirely. safe to call when no override exists (powercfg exits 0).
pub fn remove_sleep_override(log: &mut dyn FnMut(&str)) -> bool {
    let Some((exit_code, stdout, stderr)) =
        run_powercfg(&["/requestsoverride", "PROCESS", SLEEP_OVERRIDE_PROCESS], Some(log))
    else {
        return false;
    };
    if exit_code != 0 {
        let message = if !stderr.is_empty() { &stderr } else { &stdout };
        let err_line = if message.trim().is_empty() {
            format!("exit {exit_code}")
        } else {
            message.trim().lines().next().unwrap_or("").to_string()
        };
        log(&format!("warn: powercfg remove override failed: {err_line}"));
        return false;
    }
    log(&format!("sleep override removed for {SLEEP_OVERRIDE_PROCESS}"));
    true
}
