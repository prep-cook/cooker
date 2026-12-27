//! `.env` loading. The file is UTF-8 and holds `NAME=VALUE` lines, each optionally led by
//! `export`; blank lines and lines that start with `#` are skipped. A name is ASCII letters,
//! digits and `_`, not starting with a digit. A bare value is trimmed, and a `#` after a
//! space or tab starts a comment. A single-quoted value is literal; a double-quoted one has
//! the escapes `\n`, `\r`, `\t`, `\"` and `\\`. A quoted value may span lines. `$` is an
//! ordinary character. The whole file parses or nothing is set, and existing variables win.
use std::collections::BTreeMap;

const BLANK: [char; 2] = [' ', '\t'];

/// The assignments of a `.env` file; the last one of a name wins. An error names the line
/// and never quotes the input, which may hold secrets.
pub fn parse(src: &str) -> Result<BTreeMap<String, String>, String> {
    let src = src.replace("\r\n", "\n");
    let mut vars = BTreeMap::new();
    let mut rest = src.as_str();
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n']);
        if rest.is_empty() {
            return Ok(vars);
        }
        if rest.starts_with('#') {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
            continue;
        }
        let at = src.len() - rest.len();
        let (name, value, after) = assignment(rest)
            .and_then(|(name, value, after)| {
                if value.contains('\0') {
                    return Err("NUL in variable value");
                }
                Ok((name, value, after))
            })
            .map_err(|reason| {
                let line = src[..at].matches('\n').count() + 1;
                format!("line {line}: {reason}")
            })?;
        vars.insert(name.to_owned(), value);
        rest = after;
    }
}

/// The statement at the start of `src`: its name, its value and what follows it.
fn assignment(src: &str) -> Result<(&str, String, &str), &'static str> {
    let src = match src.strip_prefix("export") {
        Some(after) if after.starts_with(BLANK) => after.trim_start_matches(BLANK),
        _ => src,
    };
    let end = src.find('\n').unwrap_or(src.len());
    let (name, value) = src[..end].split_once('=').ok_or("expected NAME=VALUE")?;
    let start = end - value.len();
    let name = name.trim_end_matches(BLANK);
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("invalid variable name");
    }
    let opened = src[start..].trim_start_matches(BLANK);
    let Some(quote @ ('"' | '\'')) = opened.chars().next() else {
        let value = &src[start..end];
        let comment = value
            .match_indices('#')
            .find(|(i, _)| value[..*i].ends_with(BLANK))
            .map_or(value.len(), |(i, _)| i);
        return Ok((name, value[..comment].trim_matches(BLANK).to_owned(), &src[end..]));
    };
    let (value, after) = quoted(&opened[1..], quote)?;
    let end = after.find('\n').unwrap_or(after.len());
    let trailing = after[..end].trim_start_matches(BLANK);
    if !trailing.is_empty() && !trailing.starts_with('#') {
        return Err("text after a quoted value");
    }
    Ok((name, value, &after[end..]))
}

/// The text up to the closing `quote`, and what follows it. A backslash that starts no
/// escape stays.
fn quoted(src: &str, quote: char) -> Result<(String, &str), &'static str> {
    let mut text = String::new();
    let mut chars = src.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == quote {
            return Ok((text, &src[at + 1..]));
        }
        if c != '\\' || quote == '\'' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some((_, 'n')) => text.push('\n'),
            Some((_, 'r')) => text.push('\r'),
            Some((_, 't')) => text.push('\t'),
            Some((_, c @ ('"' | '\\'))) => text.push(c),
            Some((_, c)) => text.extend(['\\', c]),
            None => break,
        }
    }
    Err("unterminated quoted value")
}

/// Loads `<cwd>/.env`: a missing file is silent, any other failure warns and sets nothing.
/// Must run before other threads start.
pub fn load_from_working_dir() {
    let Ok(wd) = std::env::current_dir() else { return };
    let vars = match std::fs::read_to_string(wd.join(".env")) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => Err(e.to_string()),
    };
    let vars = match vars {
        Ok(vars) => vars,
        Err(e) => {
            tracing::warn!(error = %e, "failed to load .env file");
            return;
        }
    };
    for (key, value) in vars {
        if std::env::var_os(&key).is_some() {
            continue;
        }
        // SAFETY: called from `main` before the Tokio runtime or any other thread starts.
        unsafe { std::env::set_var(&key, &value) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_grammar() {
        let input = "# note\r\nexport A=1\n\n  B = two words # note\nC=#x\nD= #x\nE='$A \\n'\n\
                     F=\"a\\tb\\\"c\\\\d\\q\\n\" # note\nG=\"one\ntwo\"\nexported=${A}\nA=3\n";
        let want = [
            ("A", "3"),
            ("B", "two words"),
            ("C", "#x"),
            ("D", ""),
            ("E", "$A \\n"),
            ("F", "a\tb\"c\\d\\q\n"),
            ("G", "one\ntwo"),
            ("exported", "${A}"),
        ];
        let want: BTreeMap<_, _> = want.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        assert_eq!(parse(input), Ok(want));
    }

    #[test]
    fn errors_name_the_line_and_never_quote_the_input() {
        for (input, error) in [
            ("A=1\nfake-secret\n", "line 2: expected NAME=VALUE"),
            ("A=1\nB=fake-secret\0\nC=2", "line 2: NUL in variable value"),
            ("A=1\nB=\"fake\nsecret\0\"\nB=3", "line 2: NUL in variable value"),
            ("1A=fake-secret", "line 1: invalid variable name"),
            ("A-B=fake-secret", "line 1: invalid variable name"),
            ("=fake-secret", "line 1: invalid variable name"),
            ("A=1\nB=\"fake-secret\n\nC=2", "line 2: unterminated quoted value"),
            ("B='fake-secret", "line 1: unterminated quoted value"),
            ("A='fake' secret", "line 1: text after a quoted value"),
            ("A=\"two\nlines\" fake-secret", "line 1: text after a quoted value"),
        ] {
            assert_eq!(parse(input), Err(error.to_owned()), "{input:?}");
        }
    }
}
