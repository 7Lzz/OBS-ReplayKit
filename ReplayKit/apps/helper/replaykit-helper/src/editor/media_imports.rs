// pictures and gifs the editor lays over the video: a shape or a sticker the page drew and sent as png, or a gif, png or jpeg from the picker. each is kept as it came, by a hash of its bytes, in the clip cache where the saved copy reads it; only those three formats are taken, told apart by their first bytes rather than their names
use crate::clips::util::Sha1;
use crate::editor::{audio_imports, limits};
use crate::http::{HttpRequest, connection};
use crate::locales;
use crate::log;
use crate::storage::file_util::{self, CACHE_DONE_MARKER};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

pub const UPLOAD_PATH: &str = "/import-media/upload";
const MAX_BYTES: i64 = limits::MEDIA_IMPORT_MAX_BYTES;
const EXTENSIONS: &[&str] = &[".png", ".gif", ".jpg"];

fn root_dir() -> PathBuf {
    file_util::clip_cache_kind_dir("media")
}

fn store_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn is_id(id: &str) -> bool {
    file_util::clip_cache_is_valid_key(id)
}

fn fail(name: &str, msg: String) -> Value {
    json!({ "ok": false, "name": name, "message": msg })
}

fn name_from(raw: &str) -> String {
    audio_imports::clean_import_name(raw, &locales::message("editor.image", &[]), 60)
}

pub fn path_for(id: &str) -> Option<PathBuf> {
    if !is_id(id) {
        return None;
    }
    let dir = root_dir().join(id);
    if !dir.join(CACHE_DONE_MARKER).is_file() {
        return None;
    }
    for ext in EXTENSIONS {
        let file = dir.join(format!("media{ext}"));
        if file.is_file() {
            file_util::clip_cache_touch(&dir);
            return Some(file);
        }
    }
    None
}

pub fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("gif") => "image/gif",
        Some("jpg") => "image/jpeg",
        _ => "image/png",
    }
}

pub fn is_gif(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

pub fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 8
        && head[0] == 0x89
        && head[1] == 0x50
        && head[2] == 0x4E
        && head[3] == 0x47
        && head[4] == 0x0D
        && head[5] == 0x0A
        && head[6] == 0x1A
        && head[7] == 0x0A
    {
        return Some(".png");
    }
    if head.len() >= 6
        && head[0] == 0x47
        && head[1] == 0x49
        && head[2] == 0x46
        && head[3] == 0x38
        && (head[4] == 0x37 || head[4] == 0x39)
        && head[5] == 0x61
    {
        return Some(".gif");
    }
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        return Some(".jpg");
    }
    None
}

pub fn from_path(path_str: &str) -> Value {
    let name = name_from(path_str);
    if !audio_imports::is_usable_local_path(path_str) {
        return fail(&name, locales::message("editor.fileCannotBeUsed", &[]));
    }
    let path = Path::new(path_str);
    if file_util::is_reparse_point(path) {
        return fail(&name, locales::message("editor.fileCannotBeUsed", &[]));
    }
    if !path.is_file() {
        return fail(&name, locales::message("editor.fileWasNotFound", &[]));
    }
    let mut input = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            log::write(&format!("MediaImports: {name}: {e}"));
            return fail(&name, locales::message("editor.fileCouldNotBeOpened", &[]));
        }
    };
    let len = input.metadata().map(|m| m.len() as i64).unwrap_or(0);
    if len <= 0 {
        return fail(&name, locales::message("editor.thatFileIsEmpty", &[]));
    }
    if len > MAX_BYTES {
        return fail(&name, locales::message("editor.fileLargerThan50Mb", &[]));
    }
    let mut too_large = false;
    match receive(&name, |out| {
        let mut buf = [0u8; 65536];
        let mut hasher = Sha1::new();
        let mut copied: i64 = 0;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            copied = copied.saturating_add(n as i64);
            if copied > MAX_BYTES {
                too_large = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "media exceeds maximum size",
                ));
            }
            out.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize_hex16())
    }) {
        Ok(v) => v,
        Err(_) if too_large => fail(&name, locales::message("editor.fileLargerThan50Mb", &[])),
        Err(e) => {
            log::write(&format!("MediaImports: {name}: {e}"));
            fail(&name, locales::message("editor.fileCouldNotBeOpened", &[]))
        }
    }
}

pub fn from_upload(req: &mut HttpRequest, file_name: &str) -> (u16, Value) {
    let name = name_from(file_name);
    if req.upload_reader.is_none() || req.upload_length <= 0 {
        return (400, fail(&name, locales::message("editor.thatFileIsEmpty", &[])));
    }
    if req.upload_length > MAX_BYTES {
        return (413, fail(&name, locales::message("editor.fileLargerThan50Mb", &[])));
    }
    match receive(&name, |out| {
        connection::copy_upload_body(req, out)?;
        out.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha1::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = out.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize_hex16())
    }) {
        Ok(v) => {
            let ok = v.get("ok").and_then(Value::as_bool) == Some(true);
            (if ok { 200 } else { 400 }, v)
        }
        Err(e) => {
            log::write(&format!("MediaImports: upload of {name} failed: {e}"));
            (400, fail(&name, locales::message("editor.theFileCouldNotBeReceived", &[])))
        }
    }
}

fn receive<F>(name: &str, copy: F) -> std::io::Result<Value>
where
    F: FnOnce(&mut File) -> std::io::Result<String>,
{
    let root = root_dir();
    fs::create_dir_all(&root)?;
    let temp = root.join(format!("{}.tmp", Uuid::new_v4().simple()));
    let res = (|| -> std::io::Result<Value> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let id = copy(&mut f)?;
        f.seek(SeekFrom::Start(0))?;
        let mut head = [0u8; 8];
        let n = f.read(&mut head)?;
        drop(f);
        let Some(ext) = sniff(&head[..n]) else {
            return Ok(fail(name, locales::message("editor.onlyGifPngJpeg", &[])));
        };
        store(&temp, &id, ext, name)
    })();
    if temp.exists()
        && let Err(e) = fs::remove_file(&temp)
    {
        log::write(&format!("MediaImports: cleanup failed: {e}"));
    }
    res
}

fn store(temp: &Path, id: &str, ext: &str, name: &str) -> std::io::Result<Value> {
    let dir = root_dir().join(id);
    {
        let _g = store_gate().lock().unwrap_or_else(|e| e.into_inner());
        if !dir.join(CACHE_DONE_MARKER).is_file() {
            file_util::clip_cache_prune(&dir);
            if dir.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
            fs::create_dir_all(&dir)?;
            fs::rename(temp, dir.join(format!("media{ext}")))?;
            fs::write(dir.join(CACHE_DONE_MARKER), "ok")?;
        }
    }
    Ok(json!({
        "ok": true,
        "id": id,
        "name": name,
        "gif": ext == ".gif",
    }))
}
