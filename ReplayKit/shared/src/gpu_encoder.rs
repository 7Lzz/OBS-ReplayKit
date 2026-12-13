// detect the users gpu(s) and classify them for encoder selection, and pick the right obs recording encoder + settings for the users gpu. av1 is deliberately not offered -- most iphones and plenty of android devices have no av1 decoder, and unlike a container-tag issue theres no fix for missing silicon.
use crate::values::{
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

// one physical adapter detected on the system.
#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: Vendor,
    // nvidiagen/amdgen/intelgen snake_case value, or None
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

// resolved encoder selection for this machine.
#[derive(Clone, Debug)]
pub struct EncoderChoice {
    pub obs_encoder_id: &'static str,
    pub settings: Map<String, Value>,
    // h264 or h265, compared with the codec the settings ask for
    pub codec: &'static str,
    // nvenc, amf, qsv or x264
    pub backend: &'static str,
    pub label: String,
}

impl EncoderChoice {
    pub fn is_hardware(&self) -> bool {
        self.backend != "x264"
    }
}

fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid gpu regex")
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

// basic-display-adapter / indirect-display / remote-display drivers we want to ignore (no real encoder support, never the right answer for obs).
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

// nvidia model -> arch. ordered most-specific first; first match wins.
fn detect_nvidia_gen(name: &str) -> &'static str {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            // blackwell -- rtx 50-series (2025+). 50xx covers desktop + mobile.
            (re(r"(?i)\brtx\s*50\d{2}\b"), "blackwell"),
            // ada lovelace -- rtx 40-series (2022-2024).
            (re(r"(?i)\brtx\s*40\d{2}\b"), "ada"),
            // ampere -- rtx 30-series.
            (re(r"(?i)\brtx\s*30\d{2}\b"), "ampere"),
            // turing -- rtx 20-series + gtx 16-series.
            (re(r"(?i)\brtx\s*20\d{2}\b|\bgtx\s*16\d{2}\b|\btitan\s*rtx\b"), "turing"),
            // pascal -- gtx 10-series + titan xp; pascal quadro variants match via the p prefix.
            (re(r"(?i)\bgtx\s*10\d{2}\b|\btitan\s*xp\b|\bquadro\s*p\d"), "pascal"),
            // maxwell 2nd gen -- gtx 9-series (gm204/206). gtx 750/750ti was maxwell 1 which didnt have hevc, so we deliberately dont claim it.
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
            // rdna 4 -- rx 9000-series (forward-looking).
            (re(r"(?i)\brx\s*9\d{3}\b"), "rdna4"),
            // rdna 3 -- rx 7000-series.
            (re(r"(?i)\brx\s*7\d{3}\b"), "rdna3"),
            // rdna 2 -- rx 6000-series + rdna-2 integrated (rembrandt, ryzen 6000u/h).
            (re(r"(?i)\brx\s*6\d{3}\b|\bradeon\s+graphics\s*\(rembrandt\)"), "rdna2"),
            // rdna 1 -- rx 5000-series.
            (re(r"(?i)\brx\s*5\d{3}\b"), "rdna1"),
            // vega / radeon vii.
            (re(r"(?i)\brx\s+vega\b|\bvega\s*\d|\bradeon\s+vii\b"), "vega"),
            // polaris -- rx 4xx / 5xx (570/580/590 etc.). 5xx range conflicts with rdna1s 5000-series, so we match 3-digit 5xx only (not 4-digit 5xxx).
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
            // arc discrete + xe-hpg. arc a310/a380/a580/a750/a770 all share the alchemist hevc encode block.
            (re(r"(?i)\barc\s*a?\d{3}\b|\bxe-hpg\b"), "arc"),
            // alder/raptor/meteor lake iris xe in 12th-14th gen.
            (re(r"(?i)\b(12|13|14)\d{2}[a-z]?\b.*(uhd|iris)"), "alder_lake"),
            // tiger lake (11th gen) -- xe-lp.
            (re(r"(?i)\b11\d{2}[a-z]?\b.*(iris|xe)|\bxe\s*graphics\b"), "tiger_lake"),
            // ice lake (10th gen) -- first xe igpu.
            (re(r"(?i)\b10\d{2}[a-z]?\b.*iris"), "ice_lake"),
            // kaby lake (7th gen) hd 6xx. coffee lake (8th/9th) + comet lake (10th non-ice-lake) reuse the same igpu silicon, so they share this rule.
            (re(r"(?i)\b(uhd|hd)\s*graphics\s*6\d{2}\b"), "kaby_lake"),
            // skylake (6th gen) hd 5xx -- first with qsv hevc.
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

// map a display controller row to a GpuInfo, or None if it looks like a virtual/basic/fallback adapter we should ignore.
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
    // heuristic: igpus typically expose <2 gb adapterram (rest is shared/dynamic). discrete cards report full vram. 2 gb threshold catches apus/igpus that reserve up to 2 gb dedicated (ryzen) without losing genuinely small discrete cards from ~2014.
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

pub fn reg_query_string(hkey: HKEY, name: &str) -> Option<String> {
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

pub fn reg_query_vram(hkey: HKEY) -> i64 {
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
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&buf[..8]);
            return u64::from_le_bytes(raw) as i64;
        }
        if ty == REG_DWORD || (ty == REG_BINARY && size >= 4) {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&buf[..4]);
            let v = u32::from_le_bytes(raw);
            if v == u32::MAX {
                continue;
            }
            return v as i64;
        }
    }
    0
}

// reads the display class registry keys and fills in from dxgi when needed, avoiding wmi entirely
pub fn query_video_controllers() -> Vec<(String, i64, String)> {
    let mut rows = Vec::new();
    let class_path = wide(r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}");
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
            let sub = String::from_utf16_lossy(&name_buf[..(name_len as usize).min(name_buf.len())]);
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

// classify and sort adapter rows (discrete cards first, then nvidia -> amd -> intel -> unknown).
pub fn list_gpus_from_rows(rows: Vec<(String, i64, String)>) -> Vec<GpuInfo> {
    let mut gpus: Vec<GpuInfo> = rows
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

// every adapter we can usefully classify, discrete cards first.
pub fn list_gpus() -> Vec<GpuInfo> {
    list_gpus_from_rows(query_video_controllers())
}

// best guess at which adapter obs will use for hardware encoding. None means callers should fall back to software encode.
pub fn primary_gpu() -> Option<GpuInfo> {
    list_gpus().into_iter().next()
}

// compression-mode effort tables. balanced is the validated default (~10-11% gpu on a 3060 ti at 1080p60 hevc, vs the previous heavyweight config which sat near 30%). lower_gpu trades file size for less encoder work; smaller_files does the opposite, and tiniest goes all the way (nvenc p7 with two full resolution passes). cqp stays the same across modes -- only encoder effort changes, so visual quality is held constant while gpu/filesize move opposite directions; nvenc keeps max(4, (bf + 1) * 4) bitstream buffers (obs-nvenc), each about 23 MB of system memory at 1440p, so b-frames cost obs about 90 MB apiece; balanced drops them and moves its qp up by qp_offset, which held the same psnr on 1440p60 game footage for 7% (h.264) to 13% (hevc) bigger files and about 185 MB less memory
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

// quick sync speaks in target usages, TU1 the slowest and best to TU7 the fastest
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

// nvenc h.264. preset/multipass/lookahead/bf come from the user-selected compression_mode.
fn build_nvenc_h264(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, multipass, lookahead, bf, qp_offset) = nvenc_effort(mode);
    // lookahead and h264 b-frames: pascal+ (maxwell 2 doesnt implement lookahead).
    let pascal_plus = matches!(arch, "pascal" | "turing" | "ampere" | "ada" | "blackwell");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp + qp_offset));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("multipass".into(), json!(multipass));
    m.insert("tune".into(), json!("hq"));
    m.insert("profile".into(), json!("high"));
    // b-frames: requested count, capped by generation support.
    m.insert("bf".into(), json!(if pascal_plus { bf } else { 0 }));
    m.insert("lookahead".into(), json!(lookahead && pascal_plus));
    m
}

// nvenc hevc. profile=main keeps it 8-bit -- 10-bit hevc doubles encode cost and the dock cef preview doesnt decode hdr hevc reliably.
fn build_nvenc_hevc(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, multipass, lookahead, bf, qp_offset) = nvenc_effort(mode);
    let pascal_plus = matches!(arch, "pascal" | "turing" | "ampere" | "ada" | "blackwell");
    // nvenc hevc b-frames: turing+. pascal hevc cant use b-frames.
    let turing_plus = matches!(arch, "turing" | "ampere" | "ada" | "blackwell");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    // hevc is ~30-50% more efficient than h.264 at the same perceived quality, so we use a slightly higher cqp for the same look.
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

// amd amf h.264. filler_data off becuase for recording it just wastes disk.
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

// amf hevc (polaris+). vega+ adds b-frame support.
fn build_amf_hevc(cqp: i32, arch: &str, mode: &str) -> Map<String, Value> {
    let (preset, bf) = amf_effort(mode);
    // amf hevc b-frames: vega+ (polaris hevc has no b-frame support).
    let bf_ok = matches!(arch, "vega" | "rdna1" | "rdna2" | "rdna3" | "rdna4");
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CQP"));
    m.insert("cqp".into(), json!(cqp + 2)); // match nvenc hevc offset
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(preset));
    m.insert("profile".into(), json!("main"));
    m.insert("filler_data".into(), json!(false));
    m.insert("bf".into(), json!(if bf_ok { bf } else { 0 }));
    m
}

// quick sync h.264. icq ("intelligent constant quality") is qsvs closest equivalent to nvenc cqp -- bits track perceptual quality, not a hard bitrate.
fn build_qsv_h264(cqp: i32, mode: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("ICQ"));
    // +1 offset becuase qsv hevc is a bit less efficient than nvenc hevc.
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

// libx264 software encoder. last-resort fallback.
fn build_x264(cqp: i32, mode: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("rate_control".into(), json!("CRF"));
    // software x264 is more bit-efficient than nvenc at the same numeric value, so shift down ~2 to keep visual quality comparable without blowing up file size.
    m.insert("crf".into(), json!((cqp - 2).clamp(0, 51)));
    m.insert("keyint_sec".into(), json!(2));
    m.insert("preset".into(), json!(x264_effort(mode)));
    m.insert("profile".into(), json!("high"));
    m.insert("tune".into(), json!(""));
    m.insert("x264opts".into(), json!(""));
    m
}

// resolve codec preference + gpu + compression_mode into a concrete encoder choice. cqp is on the nvenc scale (0-51, lower = better); the chosen builder translates as needed (crf for x264, icq for qsv, etc.). compression_mode controls encoder effort (lower_gpu/balanced/smaller_files/tiniest).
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
