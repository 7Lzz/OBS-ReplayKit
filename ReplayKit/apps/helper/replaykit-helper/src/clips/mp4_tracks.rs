// reads the track boxes of an mp4 without touching the media data, and puts the audio tracks into the one state every player understands: the first audio track enabled and the others disabled, all in the same alternate group, so a player plays the mix and lists the rest as alternatives instead of playing them all at once
use crate::clips::{clip_files, util};
use crate::log;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: u32,
    pub audio: bool,
    pub video: bool,
    pub handler_name: String,
    // the 24 bit flags of the tkhd box: 1 enabled, 2 in the movie, 4 in the preview
    pub flags: u32,
    pub alternate_group: u16,
    // where the version and flags word and the alternate group of the tkhd box sit in the file, so they can be rewritten in place
    pub flags_offset: u64,
    pub group_offset: u64,
    pub version: u8,
    // the time scale of the media header, which for an audio track is its sample rate
    pub timescale: u32,
    // the name of the first sample entry of the track, which is the codec: mp4a for aac
    pub sample_entry: String,
    // the channel count of an audio sample entry, 0 when it is not one or its version keeps the count elsewhere
    pub channels: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    Nothing,
    Changed,
    Busy,
    Failed,
}

const TRACK_ENABLED: u32 = 1;
const AUDIO_ALTERNATE_GROUP: u16 = 1;

#[derive(Clone, Debug)]
struct Mp4Box {
    box_type: [u8; 4],
    start: u64,
    header_size: u64,
    size: u64,
}

impl Mp4Box {
    fn payload_start(&self) -> u64 {
        self.start + self.header_size
    }

    fn end(&self) -> u64 {
        self.start + self.size
    }
}

// reads one big endian value; returns false when the file ends first
fn read_exact_or_false<R: Read>(r: &mut R, buf: &mut [u8]) -> bool {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => got += n,
        }
    }
    true
}

fn read_u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_be(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

// the boxes lying directly between start and end; stops at the first box that does not fit, which is what a file still being written looks like
fn boxes_in<R: Read + Seek>(s: &mut R, start: u64, end: u64) -> Vec<Mp4Box> {
    let mut out = Vec::new();
    let mut head = [0u8; 8];
    let mut pos = start;
    while pos + 8 <= end {
        if s.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        if !read_exact_or_false(s, &mut head) {
            break;
        }
        let mut size = read_u32_be(&head[0..4]) as u64;
        let box_type: [u8; 4] = [head[4], head[5], head[6], head[7]];
        let mut header_size = 8u64;
        if size == 1 {
            let mut ext = [0u8; 8];
            if !read_exact_or_false(s, &mut ext) {
                break;
            }
            size = read_u64_be(&ext);
            header_size = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header_size || size > end - pos {
            break;
        }
        out.push(Mp4Box {
            box_type,
            start: pos,
            header_size,
            size,
        });
        pos += size;
    }
    out
}

fn find_box<R: Read + Seek>(s: &mut R, start: u64, end: u64, kind: &[u8; 4]) -> Option<Mp4Box> {
    boxes_in(s, start, end)
        .into_iter()
        .find(|b| &b.box_type == kind)
}

// the tracks of the file in the order of its moov box, or None when it is not an mp4 with a readable moov box
pub fn read<R: Read + Seek>(s: &mut R) -> Option<Vec<Track>> {
    let file_len = s.seek(SeekFrom::End(0)).ok()?;
    let moov = find_box(s, 0, file_len, b"moov")?;
    let mut tracks = Vec::new();
    let mut buf = [0u8; 64];

    for trak in boxes_in(s, moov.payload_start(), moov.end()) {
        if &trak.box_type != b"trak" {
            continue;
        }
        let Some(tkhd) = find_box(s, trak.payload_start(), trak.end(), b"tkhd") else {
            continue;
        };
        let Some(mdia) = find_box(s, trak.payload_start(), trak.end(), b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_box(s, mdia.payload_start(), mdia.end(), b"hdlr") else {
            continue;
        };

        if hdlr.payload_start() + 12 > hdlr.end() {
            continue;
        }
        if s.seek(SeekFrom::Start(hdlr.payload_start() + 8)).is_err() {
            continue;
        }
        if !read_exact_or_false(s, &mut buf[..4]) {
            continue;
        }
        let handler = [buf[0], buf[1], buf[2], buf[3]];
        let mut handler_name = String::new();
        if &handler == b"soun" && hdlr.payload_start() + 24 < hdlr.end() {
            let name_pos = hdlr.payload_start() + 24;
            if s.seek(SeekFrom::Start(name_pos)).is_ok() {
                let len = ((hdlr.end() - name_pos) as usize).min(buf.len());
                if read_exact_or_false(s, &mut buf[..len]) {
                    let end_nul = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
                    handler_name = String::from_utf8_lossy(&buf[..end_nul]).into_owned();
                }
            }
        }

        let mut timescale = 0u32;
        if let Some(mdhd) = find_box(s, mdia.payload_start(), mdia.end(), b"mdhd")
            && mdhd.payload_start() < mdhd.end()
            && s.seek(SeekFrom::Start(mdhd.payload_start())).is_ok()
            && read_exact_or_false(s, &mut buf[..1])
        {
            let ts_offset = mdhd.payload_start() + if buf[0] == 1 { 20 } else { 12 };
            if ts_offset + 4 <= mdhd.end()
                && s.seek(SeekFrom::Start(ts_offset)).is_ok()
                && read_exact_or_false(s, &mut buf[..4])
            {
                timescale = read_u32_be(&buf[..4]);
            }
        }

        let mut sample_entry = String::new();
        let mut channels = 0u16;
        if let Some(minf) = find_box(s, mdia.payload_start(), mdia.end(), b"minf")
            && let Some(stbl) = find_box(s, minf.payload_start(), minf.end(), b"stbl")
            && let Some(stsd) = find_box(s, stbl.payload_start(), stbl.end(), b"stsd")
            && stsd.payload_start() + 16 <= stsd.end()
        {
            // the box starts with its version and flags and the number of entries, then the first entry with its size and its name
            if s.seek(SeekFrom::Start(stsd.payload_start() + 12)).is_ok()
                && read_exact_or_false(s, &mut buf[..4])
            {
                sample_entry = String::from_utf8_lossy(&buf[..4]).into_owned();
            }
            // an audio entry goes on with six reserved bytes and its data reference, then its version, revision and vendor and then the channel count, which version 2 leaves at a fixed 3
            if &handler == b"soun"
                && stsd.payload_start() + 34 <= stsd.end()
                && s.seek(SeekFrom::Start(stsd.payload_start() + 24)).is_ok()
                && read_exact_or_false(s, &mut buf[..10])
            {
                let ver = u16::from_be_bytes([buf[0], buf[1]]);
                if ver < 2 {
                    channels = u16::from_be_bytes([buf[8], buf[9]]);
                }
            }
        }

        if s.seek(SeekFrom::Start(tkhd.payload_start())).is_err()
            || !read_exact_or_false(s, &mut buf[..4])
        {
            continue;
        }
        let version = buf[0];
        if version != 0 && version != 1 {
            continue;
        }
        let flags = read_u32_be(&buf[..4]) & 0x00FF_FFFF;
        let id_offset = tkhd.payload_start() + if version == 0 { 12 } else { 20 };
        let group_offset = tkhd.payload_start() + if version == 0 { 34 } else { 46 };
        if group_offset + 2 > tkhd.end() {
            continue;
        }
        if s.seek(SeekFrom::Start(id_offset)).is_err() || !read_exact_or_false(s, &mut buf[..4]) {
            continue;
        }
        let id = read_u32_be(&buf[..4]);
        if s.seek(SeekFrom::Start(group_offset)).is_err() || !read_exact_or_false(s, &mut buf[..2])
        {
            continue;
        }
        let alternate_group = u16::from_be_bytes([buf[0], buf[1]]);

        tracks.push(Track {
            id,
            audio: &handler == b"soun",
            video: &handler == b"vide",
            handler_name,
            flags,
            alternate_group,
            flags_offset: tkhd.payload_start(),
            group_offset,
            version,
            timescale,
            sample_entry,
            channels,
        });
    }
    Some(tracks)
}

pub fn read_file(path: &Path) -> Option<Vec<Track>> {
    let mut f = File::open(path).ok()?;
    read(&mut f)
}

pub fn read_file_checked(path: &Path) -> io::Result<Option<Vec<Track>>> {
    let mut f = File::open(path)?;
    Ok(read(&mut f))
}

// how many audio tracks a file has, 0 when it cannot be read as an mp4 (a file being written, another format)
pub fn count_audio(path: &Path) -> usize {
    read_file(path)
        .map(|tracks| tracks.into_iter().filter(|t| t.audio).count())
        .unwrap_or(0)
}

// whether the file is an mp4 whose track boxes can be read; for one that is not, a count of no audio tracks says nothing, since the file may hold audio that is not seen
pub fn is_readable(path: &Path) -> bool {
    read_file(path).is_some()
}

// the sample rate of every audio track in file order, empty when the file cannot be read as an mp4
pub fn audio_sample_rates(path: &Path) -> Vec<i32> {
    read_file(path)
        .map(|tracks| {
            tracks
                .into_iter()
                .filter(|t| t.audio)
                .map(|t| if t.timescale > 0 { t.timescale as i32 } else { 48000 })
                .collect()
        })
        .unwrap_or_default()
}

// the codec of every audio track in file order, mp4a for aac, empty when the file cannot be read as an mp4
pub fn audio_sample_entries(path: &Path) -> Vec<String> {
    read_file(path)
        .map(|tracks| {
            tracks
                .into_iter()
                .filter(|t| t.audio)
                .map(|t| t.sample_entry)
                .collect()
        })
        .unwrap_or_default()
}

// the flags every audio track should carry, by position: only the first one enabled
fn wanted_flags(track: &Track, position: usize) -> u32 {
    if position == 0 {
        track.flags | TRACK_ENABLED
    } else {
        track.flags & !TRACK_ENABLED
    }
}

fn write_track<W: Write + Seek>(s: &mut W, t: &Track, flags: u32, group: u16) -> io::Result<()> {
    let word = [
        t.version,
        ((flags >> 16) & 0xFF) as u8,
        ((flags >> 8) & 0xFF) as u8,
        (flags & 0xFF) as u8,
    ];
    s.seek(SeekFrom::Start(t.flags_offset))?;
    s.write_all(&word)?;
    s.seek(SeekFrom::Start(t.group_offset))?;
    s.write_all(&group.to_be_bytes())?;
    Ok(())
}

// makes the first audio track the enabled one and puts all audio tracks into one alternate group. only two small fields of the tkhd boxes are rewritten in place, so no offset or size of the file moves, and what was there is written back when anything goes wrong
pub fn normalize_audio(path: &Path) -> Fix {
    {
        let _reader = clip_files::read_source_guard(path);
        // looked at read only first, so a clip that needs nothing is never opened for writing
        let Some(tracks) = read_file(path) else {
            return Fix::Nothing;
        };
        let audio: Vec<Track> = tracks.into_iter().filter(|t| t.audio).collect();
        if audio.len() < 2 {
            return Fix::Nothing;
        }
        let mut needed = false;
        for (i, t) in audio.iter().enumerate() {
            if wanted_flags(t, i) != t.flags || t.alternate_group != AUDIO_ALTERNATE_GROUP {
                needed = true;
                break;
            }
        }
        if !needed {
            return Fix::Nothing;
        }
    }
    if crate::editor::job_coordinator::is_path_busy(path) {
        return Fix::Busy;
    }

    let mut outcome = Fix::Busy;
    let _ = crate::editor::job_coordinator::change_source(path, || {
        if crate::editor::job_coordinator::is_path_busy(path) {
            outcome = Fix::Busy;
            return Ok(());
        }
        let Some(tracks) = read_file(path) else {
            outcome = Fix::Nothing;
            return Ok(());
        };
        let audio: Vec<Track> = tracks.into_iter().filter(|t| t.audio).collect();
        if audio.len() < 2
            || !audio
                .iter()
                .enumerate()
                .any(|(i, t)| wanted_flags(t, i) != t.flags || t.alternate_group != AUDIO_ALTERNATE_GROUP)
        {
            outcome = Fix::Nothing;
            return Ok(());
        }
        outcome = normalize_audio_locked(path, &audio);
        Ok(())
    });
    outcome
}

fn normalize_audio_locked(path: &Path, audio: &[Track]) -> Fix {
    // the time the clip was last changed stays what it was, so a corrected clip keeps its place in the list
    let mtime_ticks = std::fs::metadata(path).ok().map(|m| util::meta_mtime_ticks(&m));
    let file_res = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path);
    let mut fs = match file_res {
        Ok(f) => f,
        // a read only file cannot be corrected, and that is not a reason to look at it again
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Fix::Nothing,
        // a sharing or lock violation: obs still holds the file open for writing, so the caller looks again later
        Err(e) if util::is_in_use_io_error(&e) => return Fix::Busy,
        Err(e) => {
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            log::write(&format!("Mp4Tracks: {fname} not corrected: {e}"));
            return Fix::Failed;
        }
    };

    let mut written: Vec<&Track> = Vec::new();
    let res = (|| -> io::Result<()> {
        for (i, t) in audio.iter().enumerate() {
            write_track(&mut fs, t, wanted_flags(t, i), AUDIO_ALTERNATE_GROUP)?;
            written.push(t);
        }
        fs.flush()?;
        let again = read(&mut fs);
        let after: Option<Vec<Track>> =
            again.map(|v| v.into_iter().filter(|t| t.audio).collect());
        let ok = after.as_ref().is_some_and(|a| {
            a.len() == audio.len()
                && a.iter().enumerate().all(|(i, t)| {
                    t.flags == wanted_flags(&audio[i], i)
                        && t.alternate_group == AUDIO_ALTERNATE_GROUP
                })
        });
        if !ok {
            return Err(io::Error::other("the track flags did not read back as written"));
        }
        Ok(())
    })();

    if let Err(e) = res {
        for t in written {
            let _ = write_track(&mut fs, t, t.flags, t.alternate_group);
        }
        let _ = fs.flush();
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        log::write(&format!("Mp4Tracks: {fname} left as it was: {e}"));
        return Fix::Failed;
    }
    drop(fs);
    if let Some(mt) = mtime_ticks {
        let _ = util::set_file_times_ticks(path, None, Some(mt));
    }
    Fix::Changed
}

// helper to build synthetic mp4 boxes for tests and hevc verification
#[cfg(test)]
pub(crate) fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_trak(
    id: u32,
    handler: &[u8; 4],
    handler_name: &str,
    flags: u32,
    alt_group: u16,
    timescale: u32,
    sample_entry: &[u8; 4],
    channels: u16,
) -> Vec<u8> {
    // tkhd v0: 4 (ver+flags) + 4 (ctime) + 4 (mtime) + 4 (id) + 4 (res) + 4 (dur) + 8 (res) + 2 (layer) + 2 (alt_group) = 36 bytes
    let mut tkhd_p = vec![0u8; 36];
    tkhd_p[0] = 0;
    tkhd_p[1] = ((flags >> 16) & 0xFF) as u8;
    tkhd_p[2] = ((flags >> 8) & 0xFF) as u8;
    tkhd_p[3] = (flags & 0xFF) as u8;
    tkhd_p[12..16].copy_from_slice(&id.to_be_bytes());
    tkhd_p[34..36].copy_from_slice(&alt_group.to_be_bytes());
    let tkhd = make_box(b"tkhd", &tkhd_p);

    // hdlr: 8 (ver/flags/predefined) + 4 (handler) + 12 (reserved) + name + 0
    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(handler);
    hdlr_p.extend_from_slice(handler_name.as_bytes());
    hdlr_p.push(0);
    let hdlr = make_box(b"hdlr", &hdlr_p);

    // mdhd v0: 12 bytes before timescale + 4 bytes timescale
    let mut mdhd_p = vec![0u8; 16];
    mdhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
    let mdhd = make_box(b"mdhd", &mdhd_p);

    // stsd: 8 (ver/flags/entry_count) + 4 (entry size) + 4 (fourcc) + 8 (res+dref) + 2 (ver) + 6 (rev/vendor) + 2 (channels) = 34 bytes
    let mut stsd_p = vec![0u8; 34];
    stsd_p[7] = 1;
    stsd_p[8..12].copy_from_slice(&26u32.to_be_bytes());
    stsd_p[12..16].copy_from_slice(sample_entry);
    stsd_p[32..34].copy_from_slice(&channels.to_be_bytes());
    let stsd = make_box(b"stsd", &stsd_p);
    let stbl = make_box(b"stbl", &stsd);
    let minf = make_box(b"minf", &stbl);

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&minf);
    let mdia = make_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    trak_p.extend_from_slice(&mdia);
    make_box(b"trak", &trak_p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_video_and_audio_tracks() {
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0");
        let v = make_trak(1, b"vide", "", 3, 0, 90000, b"hev1", 0);
        let a1 = make_trak(2, b"soun", "All audio", 3, 0, 48000, b"mp4a", 2);
        let a2 = make_trak(3, b"soun", "Discord", 3, 0, 48000, b"mp4a", 2);
        let mut moov_p = Vec::new();
        moov_p.extend_from_slice(&v);
        moov_p.extend_from_slice(&a1);
        moov_p.extend_from_slice(&a2);
        let moov = make_box(b"moov", &moov_p);

        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&moov);

        let tracks = read(&mut Cursor::new(&mp4)).unwrap();
        assert_eq!(tracks.len(), 3);
        assert!(tracks[0].video);
        assert_eq!(tracks[0].sample_entry, "hev1");
        assert!(tracks[1].audio);
        assert_eq!(tracks[1].handler_name, "All audio");
        assert_eq!(tracks[1].timescale, 48000);
        assert_eq!(tracks[1].channels, 2);
        assert_eq!(tracks[2].handler_name, "Discord");
    }

    #[test]
    fn normalizes_multi_track_audio_in_place() {
        let tmp = std::env::temp_dir().join(format!(
            "rk_mp4_norm_{}.mp4",
            uuid::Uuid::new_v4().simple()
        ));
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0");
        let v = make_trak(1, b"vide", "", 3, 0, 90000, b"avc1", 0);
        let a1 = make_trak(2, b"soun", "All audio", 3, 0, 48000, b"mp4a", 2);
        let a2 = make_trak(3, b"soun", "PC audio", 3, 0, 48000, b"mp4a", 2);
        let mut moov_p = Vec::new();
        moov_p.extend_from_slice(&v);
        moov_p.extend_from_slice(&a1);
        moov_p.extend_from_slice(&a2);
        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&make_box(b"moov", &moov_p));
        std::fs::write(&tmp, &mp4).unwrap();

        assert_eq!(normalize_audio(&tmp), Fix::Changed);
        assert_eq!(normalize_audio(&tmp), Fix::Nothing);

        let after = read_file(&tmp).unwrap();
        let audio: Vec<&Track> = after.iter().filter(|t| t.audio).collect();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].flags & 1, 1);
        assert_eq!(audio[0].alternate_group, 1);
        assert_eq!(audio[1].flags & 1, 0);
        assert_eq!(audio[1].alternate_group, 1);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn truncated_file_returns_none() {
        let bad = b"\x00\x00\x00\x20moov\x00\x00";
        assert!(read(&mut Cursor::new(bad)).is_none());
    }
}
