// gpu adapters and the hardware encoders they offer, read from the registry and dxgi with no wmi
use crate::shared_values::{
    ENCODER_AMF_H264, ENCODER_AMF_HEVC, ENCODER_NVENC_H264, ENCODER_NVENC_HEVC, ENCODER_QSV_H264,
    ENCODER_QSV_HEVC, ENCODER_X264,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY, REG_DWORD, REG_QWORD, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: Vendor,
    pub generation: Option<String>,
    pub is_discrete: bool,
    pub vram_bytes: i64,
    pub driver: String,
}

impl GpuInfo {
    pub fn gen_label(&self) -> String {
        match &self.generation {
            None => "unknown".into(),
            Some(g) => gen_label(g),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EncoderChoice {
    pub obs_encoder_id: &'static str,
    pub settings: Map<String, Value>,
    pub codec: &'static str,
    pub backend: &'static str,
    pub label: String,
}

impl EncoderChoice {
    pub fn is_hardware(&self) -> bool {
        self.backend != "x264"
    }
}

fn re(pat: &str) -> Regex {
    Regex::new(pat).unwrap()
}

fn gen_label(snake: &str) -> String {
    snake
        .split('_')
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn ignore_adapter(name: &str) -> bool {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            re(r"(?i)\bbasic\s+display\s+adapter\b"),
            re(r"(?i)\bidd\b|indirect\s+display"),
            re(r"(?i)\bremote\s+display\b"),
            re(r"(?i)\bvirtual\s+display\b"),
            re(r"(?i)\bdisplay\s*link\b"),
        ]
    });
    pats.iter().any(|p| p.is_match(name))
}

fn detect_vendor(name: &str) -> Vendor {
    static PATS: OnceLock<Vec<(Regex, Vendor)>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            (re(r"(?i)\bnvidia\b|\bgeforce\b|\bquadro\b|\brtx\b|\bgtx\b"), Vendor::Nvidia),
            (re(r"(?i)\bamd\b|\bradeon\b|\brx\s*\d"), Vendor::Amd),
            (re(r"(?i)\bintel\b|\biris\b|\barc\b|\buhd\b|\bhd\s*graphics\b"), Vendor::Intel),
        ]
    });
    for (p, v) in pats {
        if p.is_match(name) {
            return *v;
        }
    }
    Vendor::Unknown
}

fn detect_nvidia_gen(name: &str) -> &'static str {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            (re(r"(?i)\brtx\s*50\d{2}\b"), "blackwell"),
            (re(r"(?i)\brtx\s*40\d{2}\b"), "ada"),
            (re(r"(?i)\brtx\s*30\d{2}\b"), "ampere"),
            (re(r"(?i)\brtx\s*20\d{2}\b|\bgtx\s*16\d{2}\b|\btitan\s*rtx\b"), "turing"),
            (re(r"(?i)\bgtx\s*10\d{2}\b|\btitan\s*xp\b|\bquadro\s*p\d"), "pascal"),
            (re(r"(?i)\bgtx\s*9\d{2}\b|\btitan\s*x\b"), "maxwell2"),
        ]
    });
    for (p, g) in pats {
        if p.is_match(name) {
            return g;
        }
    }
    "pre_maxwell2"
}

fn detect_amd_gen(name: &str) -> &'static str {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            (re(r"(?i)\brx\s*9\d{3}\b"), "rdna4"),
            (re(r"(?i)\brx\s*7\d{3}\b"), "rdna3"),
            (re(r"(?i)\brx\s*6\d{3}\b|\bradeon\s+graphics\s*\(rembrandt\)"), "rdna2"),
            (re(r"(?i)\brx\s*5\d{3}\b"), "rdna1"),
            (re(r"(?i)\brx\s+vega\b|\bvega\s*\d|\bradeon\s+vii\b"), "vega"),
            (re(r"(?i)\brx\s*4\d{2}\b|\brx\s*5\d{2}\b"), "polaris"),
        ]
    });
    for (p, g) in pats {
        if p.is_match(name) {
            return g;
        }
    }
    "pre_polaris"
}

fn detect_intel_gen(name: &str) -> &'static str {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            (re(r"(?i)\barc\s*a?\d{3}\b|\bxe-hpg\b"), "arc"),
            (re(r"(?i)\b(12|13|14)\d{2}[a-z]?\b.*(uhd|iris)"), "alder_lake"),
            (re(r"(?i)\b11\d{2}[a-z]?\b.*(iris|xe)|\bxe\s*graphics\b"), "tiger_lake"),
            (re(r"(?i)\b10\d{2}[a-z]?\b.*iris"), "ice_lake"),
            (re(r"(?i)\b(uhd|hd)\s*graphics\s*6\d{2}\b"), "kaby_lake"),
            (re(r"(?i)\bhd\s*graphics\s*5\d{2}\b"), "skylake"),
        ]
    });
    for (p, g) in pats {
        if p.is_match(name) {
            return g;
        }
    }
    "pre_skylake"
}

pub fn classify(name: &str, vram_bytes: i64, driver: &str) -> Option<GpuInfo> {
    let name = name.trim();
    if name.is_empty() || ignore_adapter(name) {
        return None;
    }
    let vendor = detect_vendor(name);
    let generation = match vendor {
        Vendor::Nvidia => Some(detect_nvidia_gen(name).to_string()),
        Vendor::Amd => Some(detect_amd_gen(name).to_string()),
        Vendor::Intel => Some(detect_intel_gen(name).to_string()),
        Vendor::Unknown => None,
    };
    let is_discrete = vram_bytes >= 2_i64 * 1024 * 1024 * 1024 && vendor != Vendor::Intel;
    Some(GpuInfo {
        name: name.to_string(),
        vendor,
        generation,
        is_discrete,
        vram_bytes,
        driver: driver.trim().to_string(),
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_query_string(hkey: HKEY, name: &str) -> Option<String> {
    let wname = wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let err = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) };
    if err.is_err() || ty != REG_SZ || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    };
    if err.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn reg_query_vram(hkey: HKEY) -> i64 {
    for val in ["HardwareInformation.qwMemorySize", "HardwareInformation.MemorySize"] {
        let wname = wide(val);
        let mut ty = REG_VALUE_TYPE(0);
        let mut size = 0u32;
        let err = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) };
        if err.is_err() || size == 0 || size > 16 {
            continue;
        }
        let mut buf = [0u8; 16];
        let err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wname.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if err.is_err() {
            continue;
        }
        if ty == REG_QWORD || (ty == REG_BINARY && size >= 8) {
            return u64::from_le_bytes(buf[..8].try_into().unwrap()) as i64;
        }
        if ty == REG_DWORD || (ty == REG_BINARY && size >= 4) {
            return u32::from_le_bytes(buf[..4].try_into().unwrap()) as i64;
        }
    }
    0
}

// reads the display class registry keys and fills in from dxgi when needed, avoiding wmi entirely
pub fn query_video_controllers() -> Vec<(String, i64, String)> {
    let mut rows = Vec::new();
    let class_path = wide(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e96c-e325-11ce-bfc1-08002be10318}");
    let mut root = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(class_path.as_ptr()), Some(0), KEY_READ, &mut root) }.is_ok() {
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 64];
            let mut name_len = name_buf.len() as u32;
            let res = unsafe {
                RegEnumKeyExW(
                    root,
                    index,
                    Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            index += 1;
            if res.is_err() {
                break;
            }
            let sub = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            if sub.len() != 4 || !sub.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let wsub = wide(&sub);
            let mut dev = HKEY::default();
            if unsafe { RegOpenKeyExW(root, PCWSTR(wsub.as_ptr()), Some(0), KEY_READ, &mut dev) }.is_ok() {
                if let Some(desc) = reg_query_string(dev, "DriverDesc") {
                    let driver = reg_query_string(dev, "DriverVersion").unwrap_or_default();
                    let vram = reg_query_vram(dev);
                    rows.push((desc, vram, driver));
                }
                let _ = unsafe { RegCloseKey(dev) };
            }
        }
        let _ = unsafe { RegCloseKey(root) };
    }
    if rows.is_empty()
        && let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
    {
        let mut i = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
            i += 1;
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..len]);
                rows.push((name, desc.DedicatedVideoMemory as i64, String::new()));
            }
        }
    }
    rows
}

pub fn list_gpus() -> Vec<GpuInfo> {
    let mut gpus: Vec<GpuInfo> = query_video_controllers()
        .into_iter()
        .filter_map(|(n, v, d)| classify(&n, v, &d))
        .collect();
    gpus.sort_by_key(|g| {
        let rank = match g.vendor {
            Vendor::Nvidia => 0,
            Vendor::Amd => 1,
            Vendor::Intel => 2,
            Vendor::Unknown => 3,
        };
        (if g.is_discrete { 0 } else { 1 }, rank)
    });
    gpus
}

pub fn primary_gpu() -> Option<GpuInfo> {
    list_gpus().into_iter().next()
}

fn nvenc_effort(mode: &str) -> (&'static str, &'static str, bool, i32, i32) {
    match mode {
        "lower_gpu" => ("p1", "disabled", false, 0, 0),
        "smaller_files" => ("p5", "qres", true, 3, 0),
        "tiniest" => ("p7", "fullres", true, 3, 0),
        _ => ("p2", "disabled", false, 0, 2),
    }
}

fn amf_effort(mode: &str) -> (&'static str, i32) {
    match mode {
        "lower_gpu" => ("speed", 0),
        "smaller_files" | "tiniest" => ("quality", 3),
        _ => ("balanced", 2),
    }
}

fn qsv_effort(mode: &str) -> &'static str {
    match mode {
        "lower_gpu" => "TU7",
        "smaller_files" => "TU2",
        "tiniest" => "TU1",
        _ => "TU4",
    }
}

fn x264_effort(mode: &str) -> &'static str {
    match mode {
        "lower_gpu" => "superfast",
        "smaller_files" => "medium",
        "tiniest" => "slow",
        _ => "veryfast",
    }
}

fn build_nvenc_h264(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, multipass, lookahead, bf, qp_offset) = nvenc_effort(mode);
    let pascal_plus = matches!(arch, "pascal" | "turing" | "ampere" | "ada" | "blackwell");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp + qp_offset));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("multipass".into(), json!(multipass));
    m.insert("tune".into(), json!("hq"));
    m.insert("profile".into(), json!("high"));
    m.insert("bf".into(), json!(if pascal_plus { bf } else { 0 }));
    m.insert("lookahead".into(), json!(lookahead && pascal_plus));
    m
}

fn build_nvenc_hevc(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, multipass, lookahead, bf, qp_offset) = nvenc_effort(mode);
    let pascal_plus = matches!(arch, "pascal" | "turing" | "ampere" | "ada" | "blackwell");
    let turing_plus = matches!(arch, "turing" | "ampere" | "ada" | "blackwell");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp + 2 + qp_offset));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("multipass".into(), json!(multipass));
    m.insert("tune".into(), json!("hq"));
    m.insert("profile".into(), json!("main"));
    m.insert("bf".into(), json!(if turing_plus { bf } else { 0 }));
    m.insert("lookahead".into(), json!(lookahead && pascal_plus));
    m
}

fn build_amf_h264(cqp: i32, mode: &str) -> Map<String, Value> {
    let (preset, bf) = amf_effort(mode);
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("profile".into(), json!("high"));
    m.insert("filler_data".into(), json!(false));
    m.insert("bf".into(), json!(bf));
    m
}

fn build_amf_hevc(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, bf) = amf_effort(mode);
    let bf_ok = matches!(arch, "vega" | "rdna1" | "rdna2" | "rdna3" | "rdna4");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp + 2));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("profile".into(), json!("main"));
    m.insert("filler_data".into(), json!(false));
    m.insert("bf".into(), json!(if bf_ok { bf } else { 0 }));
    m
}

fn build_qsv_h264(cqp: i32, mode: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("ICQ"));
    m.insert("icq_quality".into(), json!((cqp + 1).clamp(1, 51)));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("target_usage".into(), json!(qsv_effort(mode)));
    m.insert("profile".into(), json!("high"));
    m.insert("async_depth".into(), json!(4));
    m.insert("low_power".into(), json!(false));
    m
}

fn build_qsv_hevc(cqp: i32, mode: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("ICQ"));
    m.insert("icq_quality".into(), json!((cqp + 3).clamp(1, 51)));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("target_usage".into(), json!(qsv_effort(mode)));
    m.insert("profile".into(), json!("main"));
    m.insert("async_depth".into(), json!(4));
    m.insert("low_power".into(), json!(false));
    m
}

fn build_x264(cqp: i32, mode: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CRF"));
    m.insert("crf".into(), json!((cqp - 2).clamp(0, 51)));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(x264_effort(mode)));
    m.insert("profile".into(), json!("high"));
    m.insert("tune".into(), json!(""));
    m.insert("x264opts".into(), json!(""));
    m
}

pub fn pick_encoder(gpu: Option<&GpuInfo>, codec_preference: &str, cqp: i32, compression_mode: &str) -> EncoderChoice {
    let want_hevc = codec_preference.trim().eq_ignore_ascii_case("h265");
    if let Some(gpu) = gpu {
        let arch = gpu.generation.as_deref().unwrap_or("");
        match gpu.vendor {
            Vendor::Nvidia => {
                let hevc_ok = matches!(arch, "maxwell2" | "pascal" | "turing" | "ampere" | "ada" | "blackwell");
                if want_hevc && hevc_ok {
                    return EncoderChoice {
                        obs_encoder_id: ENCODER_NVENC_HEVC,
                        settings: build_nvenc_hevc(cqp, arch, compression_mode),
                        codec: "h265",
                        backend: "nvenc",
                        label: format!("NVENC HEVC / H.265 ({})", gen_label(arch)),
                    };
                }
                return EncoderChoice {
                    obs_encoder_id: ENCODER_NVENC_H264,
                    settings: build_nvenc_h264(cqp, arch, compression_mode),
                    codec: "h264",
                    backend: "nvenc",
                    label: "NVENC H.264".into(),
                };
            }
            Vendor::Amd => {
                let hevc_ok = matches!(arch, "polaris" | "vega" | "rdna1" | "rdna2" | "rdna3" | "rdna4");
                if want_hevc && hevc_ok {
                    return EncoderChoice {
                        obs_encoder_id: ENCODER_AMF_HEVC,
                        settings: build_amf_hevc(cqp, arch, compression_mode),
                        codec: "h265",
                        backend: "amf",
                        label: format!("AMF HEVC / H.265 ({})", arch.to_ascii_uppercase()),
                    };
                }
                return EncoderChoice {
                    obs_encoder_id: ENCODER_AMF_H264,
                    settings: build_amf_h264(cqp, compression_mode),
                    codec: "h264",
                    backend: "amf",
                    label: "AMF H.264".into(),
                };
            }
            Vendor::Intel => {
                let hevc_ok = matches!(
                    arch,
                    "skylake" | "kaby_lake" | "ice_lake" | "tiger_lake" | "alder_lake" | "arc"
                );
                if want_hevc && hevc_ok {
                    return EncoderChoice {
                        obs_encoder_id: ENCODER_QSV_HEVC,
                        settings: build_qsv_hevc(cqp, compression_mode),
                        codec: "h265",
                        backend: "qsv",
                        label: format!("Quick Sync HEVC / H.265 ({})", gen_label(arch)),
                    };
                }
                return EncoderChoice {
                    obs_encoder_id: ENCODER_QSV_H264,
                    settings: build_qsv_h264(cqp, compression_mode),
                    codec: "h264",
                    backend: "qsv",
                    label: "Quick Sync H.264".into(),
                };
            }
            Vendor::Unknown => {}
        }
    }
    EncoderChoice {
        obs_encoder_id: ENCODER_X264,
        settings: build_x264(cqp, compression_mode),
        codec: "h264",
        backend: "x264",
        label: "x264 (software)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_nvenc_and_x264_matching_csharp() {
        let gpu = classify("NVIDIA GeForce RTX 4080", 16 * 1024 * 1024 * 1024, "32.0.0.1").unwrap();
        assert_eq!(gpu.vendor, Vendor::Nvidia);
        assert_eq!(gpu.generation.as_deref(), Some("ada"));
        let enc = pick_encoder(Some(&gpu), "h265", 20, "balanced");
        assert_eq!(enc.obs_encoder_id, ENCODER_NVENC_HEVC);
        assert_eq!(enc.settings.get("cqp").and_then(Value::as_i64), Some(24));
        assert_eq!(enc.settings.get("bf").and_then(Value::as_i64), Some(0));
        let sw = pick_encoder(None, "h264", 20, "balanced");
        assert_eq!(sw.obs_encoder_id, ENCODER_X264);
        assert_eq!(sw.settings.get("crf").and_then(Value::as_i64), Some(18));
    }
}
