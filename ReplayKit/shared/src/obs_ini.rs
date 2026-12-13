// reads and edits the ini files of obs (user.ini, global.ini, basic.ini) line by line and keeps every other line as obs wrote it; it reads them the way libobs does: a leading utf-8 bom is skipped, and of a section or a key that is there twice the last one counts, so a doubled section is first merged into its first place with the later values winning, which also repairs a file an older setup wrote a second [General] into. a value is never parsed, since a hotkey value is json with [ in it
use std::collections::HashMap;

fn body(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn section_name(line: &str) -> Option<&str> {
    let trimmed = body(line).trim();
    if trimmed.len() > 1 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        Some(&trimmed[1..trimmed.len() - 1])
    } else {
        None
    }
}

fn key_of(line: &str) -> Option<&str> {
    let b = body(line);
    let eq = b.find('=')?;
    if eq == 0 || b.trim_start().starts_with('#') {
        return None;
    }
    Some(&b[..eq])
}

fn section_end(lines: &[String], start: usize) -> usize {
    let mut end = start + 1;
    while end < lines.len() && section_name(&lines[end]).is_none() {
        end += 1;
    }
    end
}

// the last line of the key in its section, since that is the one obs reads
fn find_key(lines: &[String], start: usize, key: &str) -> Option<usize> {
    let mut found = None;
    let end = section_end(lines, start);
    for (i, line) in lines.iter().enumerate().take(end).skip(start + 1) {
        if key_of(line) == Some(key) {
            found = Some(i);
        }
    }
    found
}

fn find_section(lines: &[String], section: &str) -> Option<usize> {
    lines.iter().position(|l| section_name(l) == Some(section))
}

// the lines of the text with the bom gone and every doubled section merged
fn split_and_merge_lines(text: &str) -> Vec<String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    // what comes before the first header, then each section with its header line first
    let mut blocks: Vec<Vec<String>> = vec![Vec::new()];
    for line in text.split('\n') {
        if section_name(line).is_some() {
            blocks.push(Vec::new());
        }
        if let Some(last) = blocks.last_mut() {
            last.push(line.to_string());
        }
    }
    let mut merged: Vec<Vec<String>> = vec![blocks[0].clone()];
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for block in blocks.into_iter().skip(1) {
        let name = section_name(&block[0]).unwrap_or("").to_string();
        if let Some(&idx) = by_name.get(&name) {
            let target = &mut merged[idx];
            for line in block.into_iter().skip(1) {
                let Some(k) = key_of(&line).map(str::to_string) else {
                    continue;
                };
                if let Some(existing) = find_key(target, 0, &k) {
                    target[existing] = line;
                } else {
                    let mut insert = target.len();
                    while insert > 1 && body(&target[insert - 1]).trim().is_empty() {
                        insert -= 1;
                    }
                    target.insert(insert, line);
                }
            }
        } else {
            let idx = merged.len();
            by_name.insert(name, idx);
            merged.push(block);
        }
    }
    merged.into_iter().flatten().collect()
}

// [section] key value, or None
pub fn get(text: &str, section: &str, key: &str) -> Option<String> {
    let lines = split_and_merge_lines(text);
    let start = find_section(&lines, section)?;
    let at = find_key(&lines, start, key)?;
    Some(body(&lines[at])[key.len() + 1..].to_string())
}

// sets [section] key=value, adding the key at the end of its section or the section at the end of the file; the line ending of the file is kept
pub fn set(text: &str, section: &str, key: &str, value: &str) -> String {
    let mut lines = split_and_merge_lines(text);
    let Some(start) = find_section(&lines, section) else {
        let joined = lines.join("\n");
        let sep = if joined.is_empty() || joined.ends_with('\n') { "" } else { "\n" };
        return format!("{joined}{sep}\n[{section}]\n{key}={value}\n");
    };
    let ending = if lines[start].ends_with('\r') { "\r" } else { "" };
    if let Some(at) = find_key(&lines, start, key) {
        let line_ending = if lines[at].ends_with('\r') { "\r" } else { "" };
        lines[at] = format!("{key}={value}{line_ending}");
        return lines.join("\n");
    }
    // after the last line of the section, before the blank lines that lead to the next header
    let mut end = section_end(&lines, start);
    while end > start + 1 && body(&lines[end - 1]).trim().is_empty() {
        end -= 1;
    }
    lines.insert(end, format!("{key}={value}{ending}"));
    lines.join("\n")
}

// takes [section] key out; text without it comes back merged and otherwise as it was
pub fn remove(text: &str, section: &str, key: &str) -> String {
    let mut lines = split_and_merge_lines(text);
    if let Some(start) = find_section(&lines, section)
        && let Some(at) = find_key(&lines, start, key)
    {
        lines.remove(at);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_duplicate_sections_and_keeps_last_value() {
        let ini = "\u{FEFF}[General]\r\nLanguage=en-US\r\nFoo=1\r\n\r\n[General]\r\nLanguage=de-DE\r\nBar=2\r\n";
        assert_eq!(get(ini, "General", "Language").as_deref(), Some("de-DE"));
        assert_eq!(get(ini, "General", "Foo").as_deref(), Some("1"));
        assert_eq!(get(ini, "General", "Bar").as_deref(), Some("2"));
        let updated = set(ini, "General", "Language", "ja-JP");
        assert_eq!(get(&updated, "General", "Language").as_deref(), Some("ja-JP"));
        let removed = remove(&updated, "General", "Foo");
        assert_eq!(get(&removed, "General", "Foo"), None);
    }
}
