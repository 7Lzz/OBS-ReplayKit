// builds a CommandLineToArgvW-compliant command line for process arguments
pub fn build(args: &[&str]) -> String {
    let mut out = String::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        append_quoted(&mut out, arg);
    }
    out
}

pub fn build_owned(args: &[String]) -> String {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    build(&refs)
}

// follows the same backslash/quote escaping rules CommandLineToArgvW expects, matching how msvcrt-based programs (powershell.exe, schtasks.exe, wscript.exe, cmd.exe) parse their own argv.
fn append_quoted(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        out.push_str(arg);
        return;
    }

    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
            continue;
        }
        for _ in 0..backslashes {
            out.push('\\');
        }
        backslashes = 0;
        out.push(c);
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_escapes_matching_commandlinetoargvw() {
        assert_eq!(build(&["--update"]), "--update");
        assert_eq!(build(&["a b", ""]), "\"a b\" \"\"");
        assert_eq!(build(&[r#"C:\dir with space\"#]), r#""C:\dir with space\\""#);
        assert_eq!(build(&[r#"say "hi""#]), r#""say \"hi\"""#);
    }
}
