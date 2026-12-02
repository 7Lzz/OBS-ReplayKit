// Streamable authentication, uploads, compressed uploads, transcode polling, profile picture and toast notifications
pub mod auth;
pub mod clip_support;
pub mod compressed_worker;
pub mod curl;
pub mod profile_picture;
pub mod routes;
pub mod sign_in;
pub mod toast;
pub mod transcode_poll;
pub mod upload_state;
pub mod upload_worker;
pub mod uploader;

use std::path::PathBuf;

pub fn get_upload_status_snapshot() -> serde_json::Value {
    upload_state::get_upload_status_snapshot()
}

pub fn clear_auth_and_profile() -> bool {
    let auth_cleared = auth::clear_auth();
    sign_in::clear_profile() && auth_cleared
}

pub fn clear_stale_compressed_temp_files() {
    upload_state::clear_stale_compressed_temp_files();
}

pub fn enumerate_stale_temp_files(include_legacy_temp_root: bool) -> Vec<PathBuf> {
    upload_state::enumerate_stale_temp_files(include_legacy_temp_root)
}

pub fn restore_auth_at_startup() {
    auth::restore_auth_at_startup();
}

pub fn resume_transcode_polls_at_startup() {
    uploader::resume_transcode_polls_at_startup();
}

pub fn ensure_toast_registered() {
    let icon = uploader::resolve_toast_icon_path();
    toast::ensure_registered(icon.as_deref());
}

pub fn run_transcode_poll(args: &[String]) -> i32 {
    transcode_poll::run_transcode_poll_cli(args)
}

pub fn profile_picture_set_hidden(hidden: bool) -> serde_json::Value {
    profile_picture::set_hidden(hidden)
}

pub fn profile_picture_version() -> String {
    profile_picture::version()
}

pub fn effective_upload_cap() -> i64 {
    auth::get_effective_upload_cap()
}

pub fn subject_to_streamable_duration_limit() -> bool {
    auth::subject_to_streamable_duration_limit()
}

pub fn handle_account_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    routes::handle_account_routes(r)
}

pub fn handle_share_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    routes::handle_share_routes(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::constants;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STD;
    use serde_json::{Value, json};

    #[test]
    fn auth_blob_dpapi_and_base64_roundtrip() {
        let user = json!({
            "id": 42,
            "user_name": "tester",
            "plan": "pro",
        });
        let cookies = "# Netscape HTTP Cookie File\r\n.streamable.com\tTRUE\t/\tTRUE\t0\tsession\tabc123\r\n";

        let raw_enc = auth::protect_auth_blob_bytes(cookies, &user).unwrap();
        let decoded = auth::unprotect_auth_blob_bytes(&raw_enc).unwrap();
        assert_eq!(decoded["cookies"], cookies);
        assert_eq!(decoded["user"]["user_name"], "tester");
        assert!(decoded["savedAt"].as_i64().unwrap_or(0) > 0);

        // base64-wrapped DPAPI ciphertext also decodes cleanly
        let b64 = BASE64_STD.encode(&raw_enc);
        let decoded_b64 = auth::unprotect_auth_blob_bytes(b64.as_bytes()).unwrap();
        assert_eq!(decoded_b64["cookies"], cookies);
        assert_eq!(decoded_b64["user"]["plan"], "pro");
    }

    #[test]
    fn plan_limits_resolution() {
        let pro = json!({ "plan": "Pro" });
        assert_eq!(auth::resolve_plan_limits(pro.as_object()), (0, 365, "pro".into()));

        let plus = json!({ "plan_name": "plus_monthly" });
        assert_eq!(
            auth::resolve_plan_limits(plus.as_object()),
            (5i64 * 1024 * 1024 * 1024, 365, "plus_monthly".into())
        );

        let basic = json!({ "plan_slug": "basic" });
        assert_eq!(
            auth::resolve_plan_limits(basic.as_object()),
            (2i64 * 1024 * 1024 * 1024, 365, "basic".into())
        );

        let free = json!({ "plan": "free" });
        assert_eq!(
            auth::resolve_plan_limits(free.as_object()),
            (constants::HARD_UPLOAD_CAP, constants::SIGNED_IN_DEFAULT_RETENTION, "free".into())
        );
    }

    #[test]
    fn cookie_jar_formatting_filters_domains_and_control_chars() {
        let entries = vec![
            sign_in::CookieEntry {
                domain: ".streamable.com".into(),
                path: "/".into(),
                name: "sid".into(),
                value: "xyz".into(),
                is_secure: true,
                is_session: true,
                expires_unix: 0,
            },
            sign_in::CookieEntry {
                domain: "evil.example".into(),
                path: "/".into(),
                name: "sid".into(),
                value: "bad".into(),
                is_secure: true,
                is_session: false,
                expires_unix: 1_900_000_000,
            },
            sign_in::CookieEntry {
                domain: "streamable.com".into(),
                path: "/".into(),
                name: "bad\tname".into(),
                value: "1".into(),
                is_secure: false,
                is_session: false,
                expires_unix: 100,
            },
        ];
        let jar = sign_in::format_cookie_jar_entries(&entries);
        assert!(jar.starts_with("# Netscape HTTP Cookie File\r\n"));
        assert!(jar.contains(".streamable.com\tTRUE\t/\tTRUE\t0\tsid\txyz\r\n"));
        assert!(!jar.contains("evil.example"));
        assert!(!jar.contains("bad\tname"));
    }

    #[test]
    fn upload_state_transitions_and_snapshot() {
        let _g = upload_state::test_lock();
        let req_id = upload_state::new_request_id();
        upload_state::set_upload_state(upload_state::UploadStatePatch {
            request_id: Some(&req_id),
            state: Some("uploading"),
            active: Some(true),
            clip_name: Some("clip1.mp4"),
            phase: Some("preparing"),
            percent: Some(5),
            kind: Some("upload"),
            ..Default::default()
        });
        let snap1 = upload_state::get_upload_status_snapshot();
        assert_eq!(snap1["requestId"], req_id);
        assert_eq!(snap1["state"], "uploading");
        assert_eq!(snap1["active"], true);
        assert_eq!(snap1["percent"], 5);
        assert!(snap1["activeJobs"].as_u64().unwrap_or(0) >= 1);

        upload_state::set_upload_state(upload_state::UploadStatePatch {
            request_id: Some(&req_id),
            state: Some("done"),
            active: Some(false),
            phase: Some("done"),
            percent: Some(100),
            url: Some("https://streamable.com/abc123"),
            ..Default::default()
        });
        let snap2 = upload_state::get_upload_status_snapshot();
        let jobs = snap2["jobs"].as_array().unwrap();
        let found = jobs.iter().find(|j| j["requestId"] == req_id).unwrap();
        assert_eq!(found["state"], "done");
        assert_eq!(found["active"], false);
        assert_eq!(found["percent"], 100);
        assert_eq!(found["url"], "https://streamable.com/abc123");
    }

    #[test]
    fn streamable_shortcode_validation() {
        assert!(uploader::is_valid_shortcode("abc_123-XYZ"));
        assert!(!uploader::is_valid_shortcode(""));
        assert!(!uploader::is_valid_shortcode("../bad"));
        assert_eq!(
            uploader::try_parse_streamable_shortcode("https://streamable.com/abc123"),
            Some("abc123".into())
        );
        assert_eq!(
            uploader::try_parse_streamable_shortcode("http://streamable.com/abc123"),
            None
        );
        assert_eq!(
            uploader::try_parse_streamable_shortcode("https://streamable.com/a/b"),
            None
        );
    }

    #[test]
    fn authenticated_user_detection() {
        assert!(!sign_in::is_authenticated_user(None));
        assert!(!sign_in::is_authenticated_user(Some(&Value::Null)));
        assert!(!sign_in::is_authenticated_user(Some(&json!({}))));
        assert!(sign_in::is_authenticated_user(Some(&json!({ "id": 1 }))));
        assert!(sign_in::is_authenticated_user(Some(&json!({ "user_name": "alice" }))));
        assert!(sign_in::is_authenticated_user(Some(&json!({ "email": "a@b.com" }))));
    }
}
