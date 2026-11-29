// the query typed into a settings search box: the ReplayKit settings search box and the OBS
// settings search box are two views of this one string, kept in memory only and starting empty
use std::sync::{Mutex, OnceLock};

const MAX_LENGTH: usize = 120;

fn slot() -> &'static Mutex<String> {
    static QUERY: OnceLock<Mutex<String>> = OnceLock::new();
    QUERY.get_or_init(|| Mutex::new(String::new()))
}

pub fn get() -> String {
    slot().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set(query: &str) {
    let mut clean = String::new();
    for c in query.chars() {
        if !c.is_control() {
            clean.push(c);
            if clean.chars().count() >= MAX_LENGTH {
                break;
            }
        }
    }
    *slot().lock().unwrap_or_else(|e| e.into_inner()) = clean;
}
