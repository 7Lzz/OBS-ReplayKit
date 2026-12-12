// detached Streamable transcode status poller (--transcode-poll)
use crate::log;
use replaykit_shared::helper_endpoint;
use crate::state::constants;
use crate::upload::clip_support;
use crate::upload::curl;
use crate::upload::uploader;
use crate::win32;
use chrono::Local;
use regex::Regex;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

fn get_named_arg<'a>(args: &'a [String], name: &str) -> &'a str {
    for i in 0..args.len().saturating_sub(1) {
        if args[i].eq_ignore_ascii_case(name) {
            return &args[i + 1];
        }
    }
    ""
}

pub fn run_transcode_poll_cli(args: &[String]) -> i32 {
    let shortcode = get_named_arg(args, "-Shortcode");
    let clip_name = get_named_arg(args, "-ClipName");
    let db_path = get_named_arg(args, "-DbPath");
    let api = get_named_arg(args, "-Api");
    let log_path = get_named_arg(args, "-LogPath");
    let cookie_jar = get_named_arg(args, "-CookieJar");
    let quiet = get_named_arg(args, "-Quiet") == "1";
    let copy_link = get_named_arg(args, "-CopyLink") != "0";
    let notify = get_named_arg(args, "-Notify") != "0";
    let delete_jar = get_named_arg(args, "-DeleteCookieJar") == "1";

    let code = run(shortcode, clip_name, Path::new(db_path), api, log_path, cookie_jar, quiet, copy_link, notify);

    if delete_jar && !cookie_jar.is_empty() {
        let jar_path = Path::new(cookie_jar);
        let in_scratch = jar_path
            .parent()
            .is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&constants::scratch_dir().to_string_lossy()));
        static POLL_JAR_RE: OnceLock<Regex> = OnceLock::new();
        let re = POLL_JAR_RE.get_or_init(|| Regex::new(r"^streamable_poll_[a-f0-9]{32}\.cookies\.txt$").unwrap());
        let name_ok = jar_path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| re.is_match(n));
        if in_scratch && name_ok {
            let _ = fs::remove_file(jar_path);
        }
    }
    code
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    shortcode: &str,
    clip_name: &str,
    db_path: &Path,
    api: &str,
    log_path: &str,
    cookie_jar: &str,
    quiet: bool,
    copy_link: bool,
    notify: bool,
) -> i32 {
    let write_log = |msg: &str| {
        if log_path.is_empty() {
            return;
        }
        let p = Path::new(log_path);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let line = format!(
            "[{}] area=transcode shortcode={shortcode} {msg}\r\n",
            Local::now().to_rfc3339()
        );
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(line.as_bytes());
        }
    };

    write_log(&format!("start clip='{clip_name}' quiet={quiet}"));

    let mut ready_notified = false;
    let mut notify_ready = || {
        if quiet || ready_notified {
            return;
        }
        ready_notified = true;
        let url = uploader::streamable_url(shortcode);
        let mut copied = false;
        if copy_link {
            copied = win32::clipboard_set_text(&url);
            if !copied {
                write_log("clipboard copy failed");
            }
        }
        if !notify {
            write_log(&format!("ready -> link copied={copied}, notification off"));
            return;
        }
        let endpoint = format!(
            "{}/internal/clip-ready?url={}&name={}&copied={}",
            helper_endpoint::origin(helper_endpoint::current_port()),
            urlencoding::encode(&url),
            urlencoding::encode(clip_name),
            if copied { "1" } else { "0" }
        );
        let handed = curl::run(&["-s", "-S", "--max-time", "5", "-X", "POST", &endpoint])
            .map(|r| r.exit_code == 0 && (r.stdout.contains("\"ok\":true") || r.stderr.contains("\"ok\":true")))
            .unwrap_or(false);
        if !handed {
            uploader::show_upload_toast(&url, clip_name, copied);
        }
        write_log(&format!("ready -> link copied={copied}, toast handed={handed}"));
    };

    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    let scratch_dir = constants::scratch_dir();
    let _ = fs::create_dir_all(&scratch_dir);

    let mut last_written = String::new();
    let mut finished = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(5));
        let resp_path: PathBuf =
            scratch_dir.join(format!("strmbl_st_{}.txt", uuid::Uuid::new_v4().simple()));
        let mut status: Option<i32> = None;
        let mut percent = 0i32;

        let url = format!("{api}/api/v1/videos/{shortcode}");
        let resp_s = resp_path.to_string_lossy().into_owned();
        let mut cargs = vec![
            "-s",
            "-S",
            "--max-time",
            "8",
            "-H",
            "Origin: https://streamable.com",
            "-H",
            "Referer: https://streamable.com/",
            "-H",
            "Accept: application/json",
            "-A",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
            "-o",
            &resp_s,
            "-w",
            "%{http_code}",
        ];
        if !cookie_jar.is_empty() && Path::new(cookie_jar).is_file() {
            cargs.push("-b");
            cargs.push(cookie_jar);
        }
        cargs.push(&url);

        match curl::run(&cargs) {
            Ok(r) => {
                let code = r.stdout.trim().parse::<i32>().unwrap_or(0);
                if (200..300).contains(&code) && resp_path.is_file() {
                    if let Ok(body) = fs::read_to_string(&resp_path)
                        && let Ok(obj) = serde_json::from_str::<Value>(&body)
                    {
                        if let Some(st) = obj.get("status").and_then(Value::as_i64) {
                            status = Some(st as i32);
                        }
                        if let Some(pct) = obj.get("percent").and_then(Value::as_f64) {
                            percent = (pct.round() as i32).clamp(0, 100);
                        }
                    }
                } else {
                    write_log(&format!("HTTP {code}"));
                }
            }
            Err(e) => write_log(&format!("exception: {e}")),
        }
        let _ = fs::remove_file(&resp_path);

        let Some(st) = status else {
            continue;
        };
        let state_key = format!("{st}|{percent}");
        if state_key == last_written {
            if st >= 2 {
                finished = true;
                if st == 2 {
                    notify_ready();
                }
                break;
            }
            continue;
        }

        match clip_support::set_transcode(db_path, shortcode, st, percent) {
            Ok(false) => {
                write_log("upload entry removed or replaced");
                return 0;
            }
            Ok(true) => {
                last_written = state_key;
                write_log(&format!("wrote status={st} percent={percent} ready={}", st == 2));
            }
            Err(e) => {
                write_log(&format!("db update failed: {e}"));
                log::write_crash_report("transcode_persistence", &e, false);
                return 1;
            }
        }

        if st >= 2 {
            finished = true;
            if st == 2 {
                notify_ready();
            }
            break;
        }
    }

    if !finished && Instant::now() >= deadline {
        match clip_support::set_transcode(db_path, shortcode, 4, 0) {
            Ok(_) => write_log("marked status check timed out"),
            Err(e) => {
                write_log(&format!("timeout update failed: {e}"));
                log::write_crash_report("transcode_persistence", &e, false);
                return 1;
            }
        }
    }

    write_log("exit");
    0
}
