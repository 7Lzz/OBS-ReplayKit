// tracks the video encoders OBS actually loaded this session and notifies the user when a GPU
// encoder was dropped for an outdated driver, keeping settings from re-selecting a missing encoder
use crate::locales;
use crate::log;
use crate::notifications;
use crate::parent_watchdog;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy)]
struct Maker {
    name: &'static str,
    app: &'static str,
    url: &'static str,
}

const NVIDIA: Maker = Maker {
    name: "NVIDIA",
    app: "NVIDIA App",
    url: "https://www.nvidia.com/en-us/software/nvidia-app/",
};
const AMD: Maker = Maker {
    name: "AMD",
    app: "AMD Software: Adrenalin Edition",
    url: "https://www.amd.com/en/support/download/drivers.html",
};
const INTEL: Maker = Maker {
    name: "Intel",
    app: "Intel Driver & Support Assistant",
    url: "https://www.intel.com/content/www/us/en/support/detect.html",
};

const MAKERS: [Maker; 3] = [NVIDIA, AMD, INTEL];

#[derive(Default)]
struct DriverState {
    available: Option<HashSet<String>>,
    reported_obs_pid: u32,
    announced_for: String,
}

fn state() -> &'static Mutex<DriverState> {
    static STATE: OnceLock<Mutex<DriverState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DriverState::default()))
}

fn maker_of(encoder_id: &str) -> Option<Maker> {
    let id = encoder_id.to_ascii_lowercase();
    if id.contains("nvenc") {
        Some(NVIDIA)
    } else if id.contains("amf") {
        Some(AMD)
    } else if id.contains("qsv") {
        Some(INTEL)
    } else {
        None
    }
}

fn split_host_and_path(url: &str) -> Option<(&str, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("HTTP://"))?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    match rest.find('/') {
        Some(idx) => Some((&rest[..idx], &rest[idx..])),
        None => Some((rest, "/")),
    }
}

pub fn is_driver_page(url: &str) -> bool {
    let Some((host, path)) = split_host_and_path(url.trim()) else {
        return false;
    };
    MAKERS.iter().any(|m| {
        split_host_and_path(m.url)
            .is_some_and(|(mh, mp)| mh.eq_ignore_ascii_case(host) && mp.eq_ignore_ascii_case(path))
    })
}

pub fn available() -> Option<HashSet<String>> {
    let g = state().lock().unwrap_or_else(|e| e.into_inner());
    let set = g.available.as_ref()?;
    let parent_pid = parent_watchdog::get_parent_pid();
    if g.reported_obs_pid != 0 && parent_pid != 0 && g.reported_obs_pid != parent_pid {
        return None;
    }
    Some(set.clone())
}

pub fn is_available(encoder_id: &str) -> bool {
    if encoder_id.is_empty() {
        return true;
    }
    match available() {
        None => true,
        Some(set) => set.contains(&encoder_id.to_ascii_lowercase()),
    }
}

pub fn report(body: &Value) -> Value {
    let ids: Vec<String> = body
        .get("available")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() < 80)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return json!({
            "ok": false,
            "message": locales::message("settings.noEncodersWereReported", &[]),
        });
    }
    let pid = body.get("obsPid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let missing = body
        .get("missing")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let fallback = body
        .get("fallback")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let announce = {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        g.available = Some(ids.into_iter().collect());
        g.reported_obs_pid = pid;
        let session = format!("{pid}|{missing}");
        let should = !missing.is_empty() && session != g.announced_for;
        if should {
            g.announced_for = session;
        }
        should
    };

    if missing.is_empty() {
        notifications::forget("encoder-driver");
        return json!({ "ok": true });
    }
    log::write(&format!(
        "Encoder {missing} did not load in OBS; the plugin moved recording to {}",
        if fallback.is_empty() { "nothing" } else { &fallback }
    ));
    if announce {
        announce_missing(&missing, &fallback);
    }
    json!({ "ok": true, "announced": announce })
}

fn describe(encoder_id: &str) -> String {
    let id = encoder_id.to_ascii_lowercase();
    if id.contains("x264") {
        return locales::message("settings.yourProcessorX264", &[]);
    }
    let Some(maker) = maker_of(&id) else {
        return encoder_id.to_string();
    };
    let codec = if id.contains("hevc") || id.contains("h265") {
        "H.265"
    } else {
        "H.264"
    };
    let backend = if maker.name == "NVIDIA" {
        "NVENC"
    } else if maker.name == "AMD" {
        "AMF"
    } else {
        "Quick Sync"
    };
    format!("{} {codec} ({backend})", maker.name)
}

fn announce_missing(missing: &str, fallback: &str) {
    let maker = maker_of(missing);
    let gpu = maker.map(|m| m.name).unwrap_or("graphics");
    let now = if fallback.is_empty() {
        locales::message("settings.replaykitCouldNotFindAnotherEncoder", &[])
    } else {
        let mut msg = locales::message(
            "settings.toKeepClippingWorkingReplaykitSwitched",
            &[("encoder", describe(fallback))],
        );
        if fallback.to_ascii_lowercase().contains("x264") {
            msg.push(' ');
            msg.push_str(&locales::message("settings.encodingOnTheProcessorCanLower", &[]));
        }
        msg
    };
    let how = match maker {
        None => locales::message("settings.updateYourGraphicsDriverFromThe", &[]),
        Some(m) => locales::message(
            "settings.installOrOpenAppUpdateThe",
            &[("app", m.app.to_string()), ("maker", m.name.to_string())],
        ),
    };
    let body = format!(
        "{}\n\n{now}\n\n{how}",
        locales::message(
            "settings.obsCouldNotLoadTheEncoder",
            &[("encoder", describe(missing)), ("gpu", gpu.to_string())],
        )
    );
    let action = maker.map(|m| {
        json!({
            "label": locales::message("settings.getApp", &[("app", m.app.to_string())]),
            "kind": "link",
            "url": m.url,
        })
    });
    let popup = json!({
        "icon": "warning",
        "text": locales::message(
            "settings.obsCouldNotLoadTheEncoder2",
            &[("encoder", describe(missing)), ("gpu", gpu.to_string())],
        ),
        "detail": now,
        "action": action,
    });
    let url = maker.map(|m| m.url).unwrap_or("");
    let url_label = maker.map(|m| locales::message("settings.getApp", &[("app", m.app.to_string())]));
    notifications::announce(
        "warning",
        "encoder-driver",
        &locales::message("settings.updateYourGpuGraphicsDriver", &[("gpu", gpu.to_string())]),
        &body,
        Some(popup),
        url,
        url_label.as_deref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_official_driver_pages_only() {
        assert!(is_driver_page("https://www.nvidia.com/en-us/software/nvidia-app/"));
        assert!(is_driver_page("https://www.amd.com/en/support/download/drivers.html?foo=1"));
        assert!(is_driver_page("https://www.intel.com/content/www/us/en/support/detect.html"));
        assert!(!is_driver_page("https://evil.example/en-us/software/nvidia-app/"));
        assert!(!is_driver_page("https://www.nvidia.com/other"));
    }
}
