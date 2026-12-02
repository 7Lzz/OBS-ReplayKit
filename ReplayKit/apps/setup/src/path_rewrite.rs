// rewrite hardcoded C:\Users\<name> paths to the current user
use regex::Regex;
use std::sync::OnceLock;

// shared/system accounts we never want to rewrite.
const SHARED_USER_FOLDERS: &[&str] = &["public", "default", "all users", "default user"];

// matches c:\users\<x>, c:/users/<x>, or escaped c:\\users\\<x>; captures the prefix + username separately.
fn user_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(C:[\\/]+Users[\\/]+)([^\\/\s"']+)"#).unwrap())
}

// replace every c:\users\<x> with c:\users\<new_user>. preserves the separator style (single backslash, escaped backslash, or forward slash) and skips shared accounts.
pub fn rewrite_user_paths(text: &str, new_user: &str) -> String {
    user_path_re()
        .replace_all(text, |caps: &regex::Captures| {
            let prefix = &caps[1];
            let found = &caps[2];
            if SHARED_USER_FOLDERS.iter().any(|s| s.eq_ignore_ascii_case(found)) {
                caps[0].to_string()
            } else {
                format!("{prefix}{new_user}")
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_user_paths_preserving_separators_and_skipping_shared() {
        assert_eq!(
            rewrite_user_paths(r"C:\Users\Alice\Videos\clip.mp4", "Bob"),
            r"C:\Users\Bob\Videos\clip.mp4"
        );
        assert_eq!(
            rewrite_user_paths(r"C:/Users/Alice/Videos/clip.mp4", "Bob"),
            r"C:/Users/Bob/Videos/clip.mp4"
        );
        assert_eq!(
            rewrite_user_paths(r"C:\\Users\\Alice\\Videos", "Bob"),
            r"C:\\Users\\Bob\\Videos"
        );
        assert_eq!(
            rewrite_user_paths(r"C:\Users\Public\Documents", "Bob"),
            r"C:\Users\Public\Documents"
        );
        assert_eq!(
            rewrite_user_paths(r"C:\Users\Default\AppData", "Bob"),
            r"C:\Users\Default\AppData"
        );
    }
}
