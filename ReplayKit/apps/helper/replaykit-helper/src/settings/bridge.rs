// cross-domain bridge helpers and self-contained pure utilities (audio exclusions, mic id validation, clip buffer options, md5/sha1)
use crate::locales;
use crate::shared::{audio_volume, windows_env};
use crate::shared_values::{
    DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS, SHARE_WINDOW_EXE_NAME,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::OnceLock;
use windows::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory;

pub const CLIP_BUFFER_DISK: &str = "disk";
pub const CLIP_BUFFER_MEMORY: &str = "memory";
pub const MIC_DEFAULT_ID: &str = "default";
pub const MIC_VOLUME_MAX: i32 = audio_volume::MAX;
pub const MIC_SENSITIVITY_MIN: i32 = -96;
pub const MIC_SENSITIVITY_MAX: i32 = 0;
pub const MIC_SENSITIVITY_DEFAULT: i32 = -50;
pub const AUDIO_APPS_NO_APP_EXE: &str = "replaykit-no-app.exe";
const AUDIO_APPS_MAX: usize = 200;

pub fn desktop_audio_exclude_list() -> Vec<&'static str> {
    let mut list: Vec<&'static str> = DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS.to_vec();
    list.extend_from_slice(&[
        "obs64.exe",
        "obs32.exe",
        "obs.exe",
        "obs-browser-page.exe",
        "OBSReplayKit.exe",
        SHARE_WINDOW_EXE_NAME,
    ]);
    list
}

pub fn clean_exe(raw: &str) -> Option<String> {
    let mut name = raw.trim();
    if name.is_empty() {
        return None;
    }
    if name.starts_with('[')
        && let Some(close) = name.find(']')
        && close > 0
    {
        name = name[close + 1..].trim();
    }
    if name.len() < 5 || name.len() > 64 {
        return None;
    }
    if !name.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }
    for c in name.chars() {
        if (c as u32) < 32
            || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            return None;
        }
    }
    Some(name.to_string())
}

pub fn is_builtin_audio_excluded(exe: &str) -> bool {
    desktop_audio_exclude_list()
        .iter()
        .any(|e| e.eq_ignore_ascii_case(exe))
}

pub fn normalize_audio_app_choices(raw: Option<&Value>) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(source) = raw.and_then(Value::as_object) else {
        return result;
    };
    for (k, v) in source {
        if result.len() >= AUDIO_APPS_MAX {
            break;
        }
        let Some(exe) = clean_exe(k) else {
            continue;
        };
        let Some(b) = v.as_bool() else {
            continue;
        };
        if result.keys().any(|existing| existing.eq_ignore_ascii_case(&exe)) {
            continue;
        }
        result.insert(exe, Value::Bool(b));
    }
    result
}

pub fn build_audio_capture_list(mode: &str, choices: Option<&Map<String, Value>>) -> (Value, bool) {
    let mut entries = Vec::new();
    if mode == "specific" {
        if let Some(map) = choices {
            for (k, v) in map {
                if v.as_bool() != Some(true) {
                    continue;
                }
                if is_builtin_audio_excluded(k) {
                    continue;
                }
                entries.push(json!({ "value": k }));
            }
        }
        if entries.is_empty() {
            entries.push(json!({ "value": AUDIO_APPS_NO_APP_EXE }));
        }
        return (Value::Array(entries), false);
    }
    for name in desktop_audio_exclude_list() {
        entries.push(json!({ "value": name }));
    }
    (Value::Array(entries), true)
}

fn mic_endpoint_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\{0\.0\.1\.00000000\}\.\{[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\}$")
            .unwrap()
    })
}

pub fn is_valid_mic_id(id: &str) -> bool {
    id == MIC_DEFAULT_ID || mic_endpoint_re().is_match(id)
}

pub fn effective_clip_buffer_mode(settings: &Value) -> &'static str {
    if settings.get("recordingBuffer").and_then(Value::as_str) == Some(CLIP_BUFFER_MEMORY) {
        CLIP_BUFFER_MEMORY
    } else {
        CLIP_BUFFER_DISK
    }
}

pub fn clip_buffer_options() -> Value {
    json!([
        {
            "value": CLIP_BUFFER_DISK,
            "label": locales::message("wizard.disk", &[]),
            "blurb": locales::message("settings.bufferDiskBlurb", &[]),
        },
        {
            "value": CLIP_BUFFER_MEMORY,
            "label": locales::message("wizard.memory", &[]),
            "blurb": locales::message("settings.bufferMemoryBlurb", &[]),
        },
    ])
}

pub fn system_memory_gb() -> i32 {
    static GB: OnceLock<i32> = OnceLock::new();
    *GB.get_or_init(|| {
        let mut kb = 0u64;
        if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.is_ok() && kb > 0 {
            ((kb as f64) / (1024.0 * 1024.0)).round() as i32
        } else {
            0
        }
    })
}

pub struct ShareRenderDevice {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub message: String,
}

pub fn get_obs_stream_audio_render_device() -> ShareRenderDevice {
    match windows_env::find_share_cable() {
        Some((id, name)) => ShareRenderDevice {
            ok: true,
            id,
            name,
            message: String::new(),
        },
        None => ShareRenderDevice {
            ok: false,
            id: String::new(),
            name: String::new(),
            message: locales::message("screenshare.obsStreamAudioPlaybackEndpointIs", &[]),
        },
    }
}


// pure RFC 1321 MD5 digest for Bongo Cat model bake and texture hashes
pub fn md5_bytes(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn md5_file_hex(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let digest = md5_bytes(&buf);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

// pure FIPS 180-4 SHA-1 digest for imported custom icon filename deduplication
pub fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

pub fn sha1_file_prefix8(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let digest = sha1_bytes(&buf);
    Ok(digest[..4].iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321() {
        let hex = |b: [u8; 16]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(hex(md5_bytes(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(md5_bytes(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(md5_bytes(b"message digest")), "f96b697d7cb7938d525a2f31aaf161d0");
    }

    #[test]
    fn sha1_matches_fips180() {
        let hex = |b: [u8; 20]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(hex(sha1_bytes(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(sha1_bytes(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn mic_id_and_audio_exe_validation() {
        assert!(is_valid_mic_id("default"));
        assert!(is_valid_mic_id("{0.0.1.00000000}.{12345678-1234-1234-1234-123456789abc}"));
        assert!(!is_valid_mic_id("{0.0.0.00000000}.{12345678-1234-1234-1234-123456789abc}"));
        assert_eq!(clean_exe("[1234] brave.exe").as_deref(), Some("brave.exe"));
        assert_eq!(clean_exe("..\\evil.exe"), None);
        assert!(is_builtin_audio_excluded("Discord.exe"));
        assert!(is_builtin_audio_excluded("obs64.exe"));
    }
}
