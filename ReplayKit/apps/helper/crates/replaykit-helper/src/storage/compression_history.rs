// rolling 50-entry compression savings store and full-size space-savings estimator
use crate::locales;
use crate::shared_values::STATE_LAYOUT_COMPRESSION_HISTORY_FILE;
use crate::storage::compress_overwrite::{SCALE_HEIGHT_MAX, SCALE_HEIGHT_MIN};
use crate::storage::file_util;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;

const MAX_ENTRIES: usize = 50;
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Estimate {
    pub saved_fraction: f64,
    pub samples: i32,
}

impl Default for Estimate {
    fn default() -> Self {
        Self {
            saved_fraction: 0.5,
            samples: 0,
        }
    }
}

fn store_path() -> PathBuf {
    file_util::state_file_path(STATE_LAYOUT_COMPRESSION_HISTORY_FILE)
}

fn is_guid_n(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn integer(val: Option<&Value>) -> Result<i64, String> {
    val.and_then(Value::as_i64)
        .ok_or_else(|| locales::message("storage.invalidCompressionHistoryNumber", &[]))
}

fn validate(id: &str, mode: &str, before: i64, after: i64, scale: i64) -> Result<(), String> {
    if !is_guid_n(id)
        || (mode != "fast" && mode != "smaller")
        || before <= 0
        || after <= 0
        || after >= before
        || (scale != 0 && !(SCALE_HEIGHT_MIN as i64..=SCALE_HEIGHT_MAX as i64).contains(&scale))
    {
        return Err(locales::message("storage.invalidCompressionHistoryResult", &[]));
    }
    Ok(())
}

fn entries_from_db(db: &Map<String, Value>) -> Result<Vec<Value>, String> {
    if db.is_empty() {
        return Ok(Vec::new());
    }
    if db.len() != 2 || integer(db.get("version"))? != 1 {
        return Err(locales::message("storage.invalidCompressionHistoryFile", &[]));
    }
    let Some(arr) = db.get("entries").and_then(Value::as_array) else {
        return Err(locales::message("storage.invalidCompressionHistoryFile", &[]));
    };
    if arr.len() > MAX_ENTRIES {
        return Err(locales::message("storage.invalidCompressionHistoryFile", &[]));
    }
    let mut ids = HashSet::new();
    for token in arr {
        let Some(entry) = token.as_object() else {
            return Err(locales::message("storage.invalidCompressionHistoryEntry", &[]));
        };
        if entry.len() != 6 {
            return Err(locales::message("storage.invalidCompressionHistoryEntry", &[]));
        }
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            return Err(locales::message("storage.invalidCompressionHistoryEntry", &[]));
        };
        let Some(mode) = entry.get("mode").and_then(Value::as_str) else {
            return Err(locales::message("storage.invalidCompressionHistoryEntry", &[]));
        };
        validate(
            id,
            mode,
            integer(entry.get("beforeBytes"))?,
            integer(entry.get("afterBytes"))?,
            integer(entry.get("scaleHeight"))?,
        )?;
        if !ids.insert(id.to_ascii_lowercase()) || integer(entry.get("completedAt"))? <= 0 {
            return Err(locales::message("storage.invalidCompressionHistoryEntry", &[]));
        }
    }
    Ok(arr.clone())
}

pub fn prepare() -> Result<(), String> {
    file_util::clip_store_update(&store_path(), MAX_BYTES, |db| {
        let entries = entries_from_db(db)?;
        db.insert("version".into(), json!(1));
        db.insert("entries".into(), Value::Array(entries));
        Ok(true)
    })?;
    Ok(())
}

pub fn record(id: &str, mode: &str, before: i64, after: i64, scale_height: i32) -> Result<(), String> {
    validate(id, mode, before, after, scale_height as i64)?;
    file_util::clip_store_update(&store_path(), MAX_BYTES, |db| {
        let mut entries = entries_from_db(db)?;
        if let Some(existing) = entries
            .iter()
            .filter_map(Value::as_object)
            .find(|e| e.get("id").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(id)))
        {
            if existing.get("mode").and_then(Value::as_str) != Some(mode)
                || integer(existing.get("beforeBytes"))? != before
                || integer(existing.get("afterBytes"))? != after
                || integer(existing.get("scaleHeight"))? != scale_height as i64
            {
                return Err(locales::message("storage.theCompressionResultWasAlreadyRecorded", &[]));
            }
            return Ok(false);
        }
        entries.push(json!({
            "id": id,
            "mode": mode,
            "beforeBytes": before,
            "afterBytes": after,
            "scaleHeight": scale_height,
            "completedAt": file_util::now_unix_ms(),
        }));
        while entries.len() > MAX_ENTRIES {
            entries.remove(0);
        }
        db.insert("version".into(), json!(1));
        db.insert("entries".into(), Value::Array(entries));
        Ok(true)
    })?;
    Ok(())
}

pub fn get_estimate(mode: &str) -> Result<Estimate, String> {
    if mode != "fast" && mode != "smaller" {
        return Err(locales::message("storage.invalidCompressionType", &[]));
    }
    file_util::clip_store_read(&store_path(), MAX_BYTES, |db| {
        let mut res = Estimate::default();
        let mut before: i128 = 0;
        let mut saved: i128 = 0;
        for entry in entries_from_db(db)? {
            let Some(obj) = entry.as_object() else { continue };
            if obj.get("mode").and_then(Value::as_str) != Some(mode)
                || integer(obj.get("scaleHeight"))? != 0
            {
                continue;
            }
            let sz = integer(obj.get("beforeBytes"))?;
            let after = integer(obj.get("afterBytes"))?;
            before += sz as i128;
            saved += (sz - after) as i128;
            res.samples += 1;
        }
        if before > 0 {
            res.saved_fraction = saved as f64 / before as f64;
        }
        Ok(res)
    })
}
