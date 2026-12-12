// static validation of ReplayKit UI HTML/JS files: verifies #include targets, script tag balance, and JavaScript syntax via Node when available

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use replaykit_shared::schema_data;

use crate::layout::{BuildLayout, collect_files_recursive, has_ext};

const MAX_INCLUDE_DEPTH: usize = 4;

fn extract_inline_scripts(html: &str) -> Result<Vec<(usize, String)>, String> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        // ignore <script inside HTML comments
        if let Some(comment_open) = lower[..start].rfind("<!--")
            && lower[comment_open..start].find("-->").is_none()
        {
            pos = start + 7;
            continue;
        }
        let Some(tag_close_rel) = lower[start..].find('>') else {
            return Err("Unclosed <script opening tag".to_string());
        };
        let tag = &lower[start..start + tag_close_rel + 1];
        let body_start = start + tag_close_rel + 1;
        let Some(end_rel) = lower[body_start..].find("</script>") else {
            return Err("Missing closing </script> tag".to_string());
        };
        let body_end = body_start + end_rel;
        // skip external src scripts and non-JS script types (e.g. x-shader/x-fragment)
        let is_external = tag.contains(" src=");
        let is_non_js = tag.contains("type=\"x-shader")
            || tag.contains("type='x-shader")
            || tag.contains("type=\"application/json");
        if !is_external && !is_non_js {
            let line_no = html[..body_start].bytes().filter(|&b| b == b'\n').count() + 1;
            let body = &html[body_start..body_end];
            if !body.trim().is_empty() {
                out.push((line_no, body.to_string()));
            }
        }
        pos = body_end + "</script>".len();
    }
    Ok(out)
}

fn sanitize_template_placeholders(js: &str) -> String {
    // setup_installer.html / uninstall_prompt.html embed {{SETUP_STATE}} / {{UNINSTALL_STATE}} replaced by Rust at runtime
    let re = Regex::new(r"\{\{[A-Z0-9_]+\}\}").unwrap();
    re.replace_all(js, "null").into_owned()
}

fn verify_includes(
    file: &Path,
    html: &str,
    partials_dir: &Path,
    include_re: &Regex,
    visiting: &mut HashSet<String>,
    depth: usize,
) -> Result<(), String> {
    for cap in include_re.captures_iter(html) {
        let name = cap.get(1).unwrap().as_str();
        if depth >= MAX_INCLUDE_DEPTH {
            return Err(format!(
                "{}: <!--#include {name}--> exceeds max nesting depth of {MAX_INCLUDE_DEPTH}",
                file.display()
            ));
        }
        let target = partials_dir.join(format!("_{name}.html"));
        if !target.is_file() {
            return Err(format!(
                "{}: unresolved <!--#include {name}--> (missing {})",
                file.display(),
                target.display()
            ));
        }
        if !visiting.insert(name.to_string()) {
            return Err(format!(
                "{}: circular <!--#include {name}-->",
                file.display()
            ));
        }
        let body = fs::read_to_string(&target)
            .map_err(|e| format!("Could not read {}: {e}", target.display()))?;
        verify_includes(&target, &body, partials_dir, include_re, visiting, depth + 1)?;
        visiting.remove(name);
    }
    Ok(())
}

fn verify_glyphs_and_limits(
    file: &Path,
    text: &str,
    icons_dir: &Path,
    limits: &serde_json::Value,
    glyph_re: &Regex,
    limit_re: &Regex,
) -> Result<(), String> {
    for cap in glyph_re.captures_iter(text) {
        let name = cap.get(2).unwrap().as_str();
        let path = if name.contains('/') {
            icons_dir.join(format!("{}.svg", name.replace('/', "\\")))
        } else {
            icons_dir.join("glyph").join(format!("{name}.svg"))
        };
        let svg = fs::read_to_string(&path).map_err(|_| {
            format!(
                "{}: unresolved glyph {{{{glyph:{name}}}}} (missing {})",
                file.display(),
                path.display()
            )
        })?;
        let valid = svg
            .find('>')
            .zip(svg.rfind("</svg>"))
            .is_some_and(|(s, e)| s < e);
        if !valid {
            return Err(format!(
                "{}: invalid SVG glyph {name} ({})",
                file.display(),
                path.display()
            ));
        }
    }
    for cap in limit_re.captures_iter(text) {
        let key = cap.get(1).unwrap().as_str();
        let ok = limits
            .get(key)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|m| m.contains_key("min") && m.contains_key("max"));
        if !ok {
            return Err(format!(
                "{}: unknown data-limit=\"{key}\" (not a min/max range in setting_limits_json)",
                file.display()
            ));
        }
    }
    Ok(())
}

fn find_node() -> Option<PathBuf> {
    let out = Command::new("where").arg("node.exe").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

fn check_js_batch_with_node(node: &Path, items: &[(String, String)]) -> Result<(), String> {
    // parse every script in one fast Node invocation via vm.Script (syntax-only, zero execution)
    let checker = r#"
const vm = require("vm");
let raw = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (c) => { raw += c; });
process.stdin.on("end", () => {
  const items = JSON.parse(raw);
  const errors = [];
  for (const item of items) {
    try {
      new vm.Script(item.code, { filename: item.name });
    } catch (err) {
      errors.push(item.name + ": " + (err && err.message ? err.message : String(err)));
    }
  }
  if (errors.length) {
    process.stderr.write(errors.join("\n") + "\n");
    process.exit(1);
  }
});
"#;
    let payload: Vec<serde_json::Value> = items
        .iter()
        .map(|(name, code)| serde_json::json!({ "name": name, "code": code }))
        .collect();
    let json = serde_json::to_string(&payload)
        .map_err(|e| format!("Failed serializing UI check payload: {e}"))?;

    let mut child = Command::new(node)
        .args(["-e", checker])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run node for check-ui: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(json.as_bytes())
            .map_err(|e| format!("Failed writing to node stdin: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for node check-ui: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("UI JavaScript syntax check failed:\n{}", stderr.trim()));
    }
    Ok(())
}

pub fn run(layout: &BuildLayout) -> Result<(), String> {
    let ui_root = layout.kit_root.join("ui");
    let partials_dir = ui_root.join("partials");
    let setup_dir = layout.kit_root.join("apps/setup");
    let icons_dir = layout.kit_root.join("resources/icons");
    let include_re = Regex::new(r"<!--#include ([a-z][a-z0-9-]{0,40})-->").unwrap();
    let glyph_re = Regex::new(r"\{\{glyph(-quoted)?:((?:[a-z0-9-]+/)?[a-z0-9-]+)\}\}").unwrap();
    let limit_re = Regex::new(r#"data-limit="([A-Za-z0-9_]+)""#).unwrap();
    let limits = schema_data::setting_limits_json();

    let mut html_files: Vec<PathBuf> = collect_files_recursive(&ui_root)?
        .into_iter()
        .filter(|p| has_ext(p, &["html"]))
        .collect();
    for extra in ["setup_installer.html", "uninstall_prompt.html"] {
        let p = setup_dir.join(extra);
        if p.is_file() {
            html_files.push(p);
        }
    }
    html_files.sort();

    let mut js_files: Vec<PathBuf> = collect_files_recursive(&ui_root)?
        .into_iter()
        .filter(|p| has_ext(p, &["js"]))
        .collect();
    js_files.sort();

    let mut scripts: Vec<(String, String)> = Vec::new();
    let mut include_count = 0usize;

    for html_path in &html_files {
        let text = fs::read_to_string(html_path)
            .map_err(|e| format!("Could not read {}: {e}", html_path.display()))?;
        include_count += include_re.find_iter(&text).count();
        let mut visiting = HashSet::new();
        verify_includes(html_path, &text, &partials_dir, &include_re, &mut visiting, 0)?;
        verify_glyphs_and_limits(html_path, &text, &icons_dir, &limits, &glyph_re, &limit_re)?;

        let rel = html_path
            .strip_prefix(&layout.kit_root)
            .unwrap_or(html_path)
            .to_string_lossy()
            .replace('\\', "/");
        for (line_no, body) in extract_inline_scripts(&text)
            .map_err(|e| format!("{rel}: {e}"))?
        {
            let clean = sanitize_template_placeholders(&body);
            scripts.push((format!("{rel}:{line_no}"), clean));
        }
    }

    let js_include_re = Regex::new(r"(?m)^[ \t]*//#include ([a-z][a-z0-9-]{0,40})[ \t]*\r?$").unwrap();
    for js_path in &js_files {
        let code = fs::read_to_string(js_path)
            .map_err(|e| format!("Could not read {}: {e}", js_path.display()))?;
        verify_glyphs_and_limits(js_path, &code, &icons_dir, &limits, &glyph_re, &limit_re)?;
        let rel = js_path
            .strip_prefix(&layout.kit_root)
            .unwrap_or(js_path)
            .to_string_lossy()
            .replace('\\', "/");
        if code.contains("//#include ") {
            let mut missing: Option<String> = None;
            let expanded = js_include_re
                .replace_all(&code, |caps: &regex::Captures| {
                    let name = &caps[1];
                    let target = partials_dir.join(format!("_{name}.js"));
                    if !target.is_file() {
                        missing = Some(format!("{rel}: unresolved //#include {name} (missing {})", target.display()));
                        return String::new();
                    }
                    include_count += 1;
                    fs::read_to_string(&target).unwrap_or_default()
                })
                .into_owned();
            if let Some(err) = missing {
                return Err(err);
            }
            scripts.push((rel, expanded));
        } else {
            scripts.push((rel, code));
        }
    }

    // verify no stray unresolved #include names that fail the valid identifier regex
    let loose_include_re = Regex::new(r"<!--#include\s+([^>]+)-->").unwrap();
    let mut bad_includes: HashMap<String, String> = HashMap::new();
    for html_path in &html_files {
        let text = fs::read_to_string(html_path).unwrap_or_default();
        for cap in loose_include_re.captures_iter(&text) {
            let full = cap.get(0).unwrap().as_str();
            if !include_re.is_match(full) {
                bad_includes.insert(html_path.display().to_string(), full.to_string());
            }
        }
    }
    if !bad_includes.is_empty() {
        let lines: Vec<String> = bad_includes
            .into_iter()
            .map(|(k, v)| format!("{k}: malformed include {v}"))
            .collect();
        return Err(lines.join("\n"));
    }

    let node = find_node().ok_or_else(|| {
        "node.exe is required for `cargo xtask check-ui` JS syntax verification (fail-closed)."
            .to_string()
    })?;
    check_js_batch_with_node(&node, &scripts)?;
    println!(
        "Checked {} HTML files ({} includes) and {} JS scripts via Node.",
        html_files.len(),
        include_count,
        scripts.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_js_scripts_and_skips_shaders_and_comments() {
        let html = r#"
<!-- <script>broken(</script> -->
<script type="x-shader/x-fragment">float x = 1.0;</script>
<script src="/clip-app.js"></script>
<script>const a = 1;</script>
<script>window.__SETUP = {{SETUP_STATE}};</script>
"#;
        let found = extract_inline_scripts(html).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, "const a = 1;");
        assert_eq!(
            sanitize_template_placeholders(&found[1].1),
            "window.__SETUP = null;"
        );
    }
}
