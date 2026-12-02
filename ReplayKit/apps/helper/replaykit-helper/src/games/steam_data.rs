// Readers of the steam text files (libraryfolders.vdf, the app manifests) and of the binary app cache, which refuse anything they do not understand
use crate::locales;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::path::Path;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

struct TextReader {
    text: Vec<char>,
    at: usize,
    tokens: usize,
    structural: bool,
}

impl TextReader {
    fn token(&mut self) -> Result<Option<String>, String> {
        self.structural = false;
        self.tokens += 1;
        if self.tokens > 100_000 {
            return Err(locales::message("clips.steamMetadataIsTooComplex", &[]));
        }
        while self.at < self.text.len() {
            if self.text[self.at].is_whitespace() {
                self.at += 1;
                continue;
            }
            if self.text[self.at] == '/' && self.at + 1 < self.text.len() && self.text[self.at + 1] == '/' {
                while self.at < self.text.len() && self.text[self.at] != '\n' {
                    self.at += 1;
                }
                continue;
            }
            break;
        }
        if self.at == self.text.len() {
            return Ok(None);
        }
        let first = self.text[self.at];
        self.at += 1;
        if first == '{' || first == '}' {
            self.structural = true;
            return Ok(Some(first.to_string()));
        }
        if first != '"' {
            return Err("Unsupported Steam text token.".into());
        }
        let mut value = String::new();
        let mut count = 0usize;
        while self.at < self.text.len() && count <= 4096 {
            let mut next = self.text[self.at];
            self.at += 1;
            if next == '"' {
                return Ok(Some(value));
            }
            if next == '\\' && self.at < self.text.len() && (self.text[self.at] == '\\' || self.text[self.at] == '"') {
                next = self.text[self.at];
                self.at += 1;
            }
            value.push(next);
            count += 1;
        }
        Err(locales::message("clips.invalidSteamTextString", &[]))
    }

    fn object(&mut self, depth: usize) -> Result<Map<String, Value>, String> {
        if depth > 32 {
            return Err(locales::message("clips.steamMetadataIsTooDeep", &[]));
        }
        let mut result = Map::new();
        loop {
            let key = self.token()?;
            let closing = self.structural && key.as_deref() == Some("}");
            if key.is_none() || closing {
                if (depth == 0) != key.is_none() {
                    return Err(locales::message("clips.invalidSteamTextObject", &[]));
                }
                return Ok(result);
            }
            let key = key.unwrap_or_default();
            if self.structural || result.keys().any(|k| k.eq_ignore_ascii_case(&key)) {
                return Err(locales::message("clips.invalidSteamTextField", &[]));
            }
            let value = self.token()?;
            if value.is_none() || (self.structural && value.as_deref() == Some("}")) {
                return Err(locales::message("clips.invalidSteamTextField", &[]));
            }
            let token = if self.structural { Value::Object(self.object(depth + 1)?) } else { Value::String(value.unwrap_or_default()) };
            result.insert(key, token);
        }
    }
}

fn open(file: &Path, limit: u64) -> Result<File, String> {
    let link_meta = std::fs::symlink_metadata(file).map_err(|e| e.to_string())?;
    if link_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(locales::message("clips.steamMetadataIsTooLargeOr", &[]));
    }
    let f = File::open(file).map_err(|e| e.to_string())?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if meta.len() <= limit {
        return Ok(f);
    }
    Err(locales::message("clips.steamMetadataIsTooLargeOr", &[]))
}

pub(crate) fn parse_text(s: &str) -> Result<Map<String, Value>, String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() > 1024 * 1024 {
        return Err(locales::message("clips.steamTextMetadataIsTooLarge", &[]));
    }
    TextReader { text: chars, at: 0, tokens: 0, structural: false }.object(0)
}

pub fn text(file: &Path) -> Result<Map<String, Value>, String> {
    let mut f = open(file, 1024 * 1024)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&bytes);
    let s = std::str::from_utf8(body).map_err(|e| e.to_string())?;
    parse_text(s)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn eof() -> String {
        "Unable to read beyond the end of the stream.".into()
    }
    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.data.get(self.pos).ok_or_else(Self::eof)?;
        self.pos += 1;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let s = self.data.get(self.pos..self.pos + 4).ok_or_else(Self::eof)?;
        self.pos += 4;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let s = self.data.get(self.pos..self.pos + 8).ok_or_else(Self::eof)?;
        self.pos += 8;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_le_bytes(a))
    }
    fn string(&mut self) -> Result<String, String> {
        let mut bytes = Vec::new();
        for _ in 0..=4096 {
            let next = self.byte()?;
            if next == 0 {
                return String::from_utf8(bytes).map_err(|e| e.to_string());
            }
            bytes.push(next);
        }
        Err(locales::message("clips.steamMetadataStringIsTooLong", &[]))
    }
}

fn binary(reader: &mut Reader<'_>, strings: Option<&[String]>, tokens: &mut usize, depth: usize) -> Result<Map<String, Value>, String> {
    if depth > 32 {
        return Err(locales::message("clips.steamMetadataIsTooDeep", &[]));
    }
    let mut result = Map::new();
    loop {
        *tokens += 1;
        if *tokens > 100_000 {
            return Err(locales::message("clips.steamMetadataIsTooComplex", &[]));
        }
        let kind = reader.byte()?;
        if kind == 8 {
            return Ok(result);
        }
        let key = match strings {
            None => reader.string()?,
            Some(table) => {
                let index = reader.u32()? as usize;
                table.get(index).cloned().ok_or_else(|| locales::message("clips.invalidSteamStringIndex", &[]))?
            }
        };
        let value = match kind {
            0 => Value::Object(binary(reader, strings, tokens, depth + 1)?),
            1 => Value::String(reader.string()?),
            2 | 3 | 4 | 6 => json!(reader.u32()?),
            7 | 10 => json!(reader.u64()?),
            _ => return Err(locales::message("clips.unsupportedSteamBinaryType", &[])),
        };
        if result.keys().any(|k| k.eq_ignore_ascii_case(&key)) {
            return Err(locales::message("clips.duplicateSteamMetadataField", &[]));
        }
        result.insert(key, value);
    }
}

// the cache grows with the games an account owns; only the records of installed games are read and the rest are jumped over, so a large one costs little
pub fn apps(file: &Path, wanted: &HashSet<u32>) -> Result<HashMap<u32, Map<String, Value>>, String> {
    let mut result = HashMap::new();
    let mut f = open(file, 256 * 1024 * 1024)?;
    let length = f.metadata().map_err(|e| e.to_string())?.len();
    let read_at = |f: &mut File, pos: u64, n: usize| -> Result<Vec<u8>, String> {
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; n];
        f.read_exact(&mut buf).map_err(|_| Reader::eof())?;
        Ok(buf)
    };
    let head = read_at(&mut f, 0, 8)?;
    let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let universe = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    let version = magic & 255;
    if (magic >> 8) != 0x075644 || !(39..=41).contains(&version) || universe != 1 {
        return Err(locales::message("clips.unsupportedSteamAppCache", &[]));
    }
    let mut strings: Option<Vec<String>> = None;
    let mut limit = length;
    let mut position: u64 = 8;
    if version == 41 {
        let t = read_at(&mut f, 8, 8)?;
        let table = i64::from_le_bytes([t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]]);
        if table < 16 || table as u64 > length.saturating_sub(4) {
            return Err(locales::message("clips.invalidSteamStringTable", &[]));
        }
        f.seek(SeekFrom::Start(table as u64)).map_err(|e| e.to_string())?;
        let mut rest = Vec::new();
        f.read_to_end(&mut rest).map_err(|e| e.to_string())?;
        let mut r = Reader { data: &rest, pos: 0 };
        let count = r.u32()?;
        if count > 200_000 {
            return Err(locales::message("clips.steamStringTableIsTooLarge", &[]));
        }
        let mut table_strings = Vec::with_capacity(count as usize);
        for _ in 0..count {
            table_strings.push(r.string()?);
        }
        strings = Some(table_strings);
        position = 16;
        limit = table as u64;
    }
    let mut records = 0;
    while records < 1_000_000 && position + 4 <= limit {
        records += 1;
        let h = read_at(&mut f, position, 4)?;
        let id = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        position += 4;
        if id == 0 {
            return Ok(result);
        }
        let s = read_at(&mut f, position, 4)?;
        let size = u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as u64;
        position += 4;
        let end = position + size;
        let header: u64 = if version >= 40 { 60 } else { 40 };
        if size < header || end > limit {
            return Err(locales::message("clips.invalidSteamAppRecord", &[]));
        }
        if wanted.contains(&id) {
            if size > 2 * 1024 * 1024 {
                return Err(locales::message("clips.steamAppRecordIsTooLarge", &[]));
            }
            let bytes = read_at(&mut f, position + header, (size - header) as usize)?;
            let mut fields = Reader { data: &bytes, pos: 0 };
            let mut tokens = 0usize;
            let app = binary(&mut fields, strings.as_deref(), &mut tokens, 0)?;
            if fields.pos != bytes.len() {
                return Err(locales::message("clips.invalidSteamAppPayload", &[]));
            }
            let info = app.get("appinfo").and_then(Value::as_object).cloned().unwrap_or(app);
            result.insert(id, info);
        }
        position = end;
    }
    Err(locales::message("clips.invalidSteamCacheFooter", &[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_libraryfolders_vdf_with_comments_and_escapes() {
        let vdf = r#"
// steam library list
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
        "label"     "Main \"Drive\""
    }
    "1"     "D:\\SteamLibrary"
}
"#;
        let doc = parse_text(vdf).expect("valid libraryfolders.vdf");
        let libs = doc.get("libraryfolders").and_then(Value::as_object).unwrap();
        assert_eq!(libs.len(), 2);
        assert_eq!(libs["0"]["path"].as_str(), Some(r"C:\Program Files (x86)\Steam"));
        assert_eq!(libs["0"]["label"].as_str(), Some("Main \"Drive\""));
        assert_eq!(libs["1"].as_str(), Some(r"D:\SteamLibrary"));
    }

    #[test]
    fn parse_appmanifest_acf() {
        let acf = r#"
"AppState"
{
    "appid"         "730"
    "Universe"      "1"
    "name"          "Counter-Strike 2"
    "StateFlags"    "4"
    "installdir"    "Counter-Strike Global Offensive"
}
"#;
        let doc = parse_text(acf).expect("valid appmanifest");
        let state = doc.get("AppState").and_then(Value::as_object).unwrap();
        assert_eq!(state["appid"].as_str(), Some("730"));
        assert_eq!(state["StateFlags"].as_str(), Some("4"));
        assert_eq!(state["name"].as_str(), Some("Counter-Strike 2"));
        assert_eq!(state["installdir"].as_str(), Some("Counter-Strike Global Offensive"));
    }

    #[test]
    fn vdf_rejects_malformed_inputs() {
        // duplicate case-insensitive keys
        assert!(parse_text(r#""a" "1" "A" "2""#).is_err());
        // unexpected closing brace at root
        assert!(parse_text(r#""a" "1" }"#).is_err());
        // unclosed object
        assert!(parse_text(r#""a" { "b" "1""#).is_err());
        // unclosed string
        assert!(parse_text(r#""a" "unterminated"#).is_err());
        // bare token
        assert!(parse_text(r#"bare "1""#).is_err());
    }

    fn build_appinfo_v41(entries: &[(u32, &str, &str)]) -> Vec<u8> {
        // string table: 0="appinfo", 1="common", 2="type", 3="name"
        let strings = ["appinfo", "common", "type", "name"];
        let mut out = Vec::new();
        // magic = (0x075644 << 8) | 41, universe = 1, placeholder string table offset
        out.extend_from_slice(&((0x075644u32 << 8) | 41).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        let offset_pos = out.len();
        out.extend_from_slice(&0i64.to_le_bytes());

        for &(app_id, kind, name) in entries {
            let mut payload = Vec::new();
            // type 0 ("appinfo") -> type 0 ("common") -> type 1 ("type") = kind, type 1 ("name") = name, 8, 8, 8
            payload.push(0);
            payload.extend_from_slice(&0u32.to_le_bytes());
            payload.push(0);
            payload.extend_from_slice(&1u32.to_le_bytes());
            payload.push(1);
            payload.extend_from_slice(&2u32.to_le_bytes());
            payload.extend_from_slice(kind.as_bytes());
            payload.push(0);
            payload.push(1);
            payload.extend_from_slice(&3u32.to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.push(8);
            payload.push(8);
            payload.push(8);

            let size = 60u32 + payload.len() as u32;
            out.extend_from_slice(&app_id.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&[0u8; 60]);
            out.extend_from_slice(&payload);
        }
        // terminator app id = 0
        out.extend_from_slice(&0u32.to_le_bytes());

        let table_offset = out.len() as i64;
        out[offset_pos..offset_pos + 8].copy_from_slice(&table_offset.to_le_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        for s in strings {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        out
    }

    #[test]
    fn binary_appinfo_v41_reads_wanted_and_skips_unwanted() {
        let dir = std::env::temp_dir().join(format!("rk_test_vdf_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("appinfo.vdf");
        let raw = build_appinfo_v41(&[(730, "Game", "Counter-Strike 2"), (228980, "Tool", "Steamworks")]);
        std::fs::write(&file, &raw).unwrap();

        let wanted: HashSet<u32> = [730].into_iter().collect();
        let parsed = apps(&file, &wanted).expect("valid v41 appinfo");
        assert_eq!(parsed.len(), 1);
        assert!(!parsed.contains_key(&228980));
        assert_eq!(parsed[&730]["common"]["type"].as_str(), Some("Game"));
        assert_eq!(parsed[&730]["common"]["name"].as_str(), Some("Counter-Strike 2"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_appinfo_rejects_bad_magic() {
        let dir = std::env::temp_dir().join(format!("rk_test_vdf_bad_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("appinfo.vdf");
        std::fs::write(&file, [0u8; 32]).unwrap();
        assert!(apps(&file, &HashSet::new()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
