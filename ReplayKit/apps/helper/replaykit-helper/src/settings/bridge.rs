// cross-domain bridge helpers delegating to canonical owners (audio::audio_apps, audio::mic_audio, clips::clip_buffer, clips::util) plus MD5 for Bongo Cat
use crate::audio::{audio_apps, mic_audio};
use crate::clips::{clip_buffer, util as clips_util};
use crate::locales;
use crate::shared::windows_env;
use replaykit_shared::schema_data;
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

pub const CLIP_BUFFER_DISK: &str = schema_data::CLIP_BUFFER_DISK;
pub const CLIP_BUFFER_MEMORY: &str = schema_data::CLIP_BUFFER_MEMORY;
pub const MIC_DEFAULT_ID: &str = crate::shared_values::DEFAULT_MIC_DEVICE_ID;
pub const MIC_VOLUME_MAX: i32 = schema_data::MIC_VOLUME_MAX;
pub const MIC_SENSITIVITY_MIN: i32 = schema_data::MIC_SENSITIVITY_MIN;
pub const MIC_SENSITIVITY_MAX: i32 = schema_data::MIC_SENSITIVITY_MAX;
pub const MIC_SENSITIVITY_DEFAULT: i32 = schema_data::DEFAULT_MIC_SENSITIVITY;
pub const AUDIO_APPS_NO_APP_EXE: &str = audio_apps::NO_APP_EXE;

pub fn desktop_audio_exclude_list() -> Vec<&'static str> {
    audio_apps::desktop_audio_exclude_list()
}

pub fn clean_exe(raw: &str) -> Option<String> {
    audio_apps::clean_exe(Some(raw))
}

pub fn is_builtin_audio_excluded(exe: &str) -> bool {
    audio_apps::is_builtin_excluded(exe)
}

pub fn normalize_audio_app_choices(raw: Option<&Value>) -> Map<String, Value> {
    audio_apps::normalize_choices(raw)
}

pub fn build_audio_capture_list(mode: &str, choices: Option<&Map<String, Value>>) -> (Value, bool) {
    let (entries, exclude) = audio_apps::build_capture_list(mode, choices);
    (Value::Array(entries), exclude)
}

pub fn is_valid_mic_id(id: &str) -> bool {
    mic_audio::is_valid_mic_id(id)
}

pub fn effective_clip_buffer_mode(settings: &Value) -> &'static str {
    let empty = Map::new();
    clip_buffer::effective_mode(settings.as_object().unwrap_or(&empty))
}

pub fn clip_buffer_options() -> Value {
    clip_buffer::options()
}

pub fn system_memory_gb() -> i32 {
    clip_buffer::system_memory_gb()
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

pub fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    clips_util::sha1_digest(data)
}

pub fn sha1_file_prefix8(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = clips_util::Sha1::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let digest = h.finalize();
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
