// tells the build whether a newer ffmpeg release is out: compares downloads/ffmpeg-tools.zip against the latest gyan.dev essentials release; only reports and never fails the build

use std::cmp::Ordering;
use std::fs::File;
use std::path::Path;

use regex::Regex;
use zip::ZipArchive;

use crate::http;
use crate::layout::BuildLayout;

const LATEST_URL: &str = "https://www.gyan.dev/ffmpeg/builds/release-version";

fn write_warning(text: &str) {
    println!("\x1b[33mWARNING: {text}\x1b[0m");
}

fn zip_version(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let re = Regex::new(r"^ffmpeg-([0-9][0-9.]*)-").unwrap();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).ok()?;
        let name = entry.name().replace('\\', "/");
        if let Some(cap) = re.captures(&name) {
            return Some(cap[1].trim_end_matches('.').to_string());
        }
    }
    None
}

fn parse_quad(ver: &str) -> Option<[u32; 4]> {
    let mut parts = [0u32; 4];
    for (i, seg) in ver.split('.').take(4).enumerate() {
        parts[i] = seg.parse::<u32>().ok()?;
    }
    Some(parts)
}

fn compare_version(a: &str, b: &str) -> Ordering {
    match (parse_quad(a), parse_quad(b)) {
        (Some(va), Some(vb)) => va.cmp(&vb),
        _ => a.cmp(b),
    }
}

pub fn run(layout: &BuildLayout) {
    let repo_zip = layout.kit_root.join("downloads").join("ffmpeg-tools.zip");
    let current = if repo_zip.is_file() {
        zip_version(&repo_zip)
    } else {
        None
    };
    let Some(current) = current else {
        write_warning("Could not read the ffmpeg version of downloads\\ffmpeg-tools.zip.");
        return;
    };

    let ver_re = Regex::new(r"^[0-9]+(\.[0-9]+){0,3}$").unwrap();
    let latest = http::get_text(LATEST_URL, 6_000).ok().and_then(|s| {
        let t = s.trim().to_string();
        if ver_re.is_match(&t) { Some(t) } else { None }
    });

    match latest {
        None => {
            write_warning(&format!(
                "Could not reach {LATEST_URL} to check for a newer ffmpeg (repo has {current})."
            ));
        }
        Some(latest) if compare_version(&latest, &current) == Ordering::Greater => {
            write_warning(&format!(
                "A new release of ffmpeg is available: {current} -> {latest}"
            ));
            write_warning(&format!(
                "To update, replace ReplayKit\\downloads\\ffmpeg-tools.zip with the gyan.dev ffmpeg-{latest}-essentials_build zip. Commit the archive, then update VIDEO_TOOLS_ARCHIVE_URL to pin that commit and update VIDEO_TOOLS_FFMPEG_SHA256 and VIDEO_TOOLS_FFPROBE_SHA256 in shared\\src\\values.rs."
            ));
        }
        Some(_) => {
            println!("\x1b[32mffmpeg {current} is the latest release.\x1b[0m");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        assert_eq!(compare_version("8.1.1", "8.1"), Ordering::Greater);
        assert_eq!(compare_version("9.0.2", "8.1.1"), Ordering::Greater);
        assert_eq!(compare_version("8.1.1", "8.1.1"), Ordering::Equal);
    }
}
