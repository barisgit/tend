//! restic `--exclude-file` lines that match exactly one path (measured on restic 0.19.1).
//!
//! restic trims each line, expands `$VAR`, and matches components with Go's
//! `filepath.Match`. So `[ ] * ? \` are backslash-escaped, `$` is written `$$`, and trailing
//! whitespace is written as a one-character class (`trail[ ]`). Unescaped, `br[1]` would
//! exclude the sibling `br1` and `trail ` would exclude `trail`.

use std::path::Path;

/// The exclude line for `path`, or `None` when no line can match it exactly (a newline or
/// carriage return in the name, or a name that is not UTF-8). Such paths are backed up.
pub fn line(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if text.contains(['\n', '\r']) {
        return None;
    }
    let mut line = String::with_capacity(text.len() + 8);
    let trailing = text.chars().next_back().filter(|c| c.is_whitespace());
    let body = match trailing {
        Some(c) => &text[..text.len() - c.len_utf8()],
        None => text,
    };
    for c in body.chars() {
        match c {
            '[' | ']' | '*' | '?' | '\\' => {
                line.push('\\');
                line.push(c);
            }
            '$' => line.push_str("$$"),
            _ => line.push(c),
        }
    }
    if let Some(c) = trailing {
        line.push('[');
        line.push(c);
        line.push(']');
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_every_character_restic_would_interpret() {
        assert_eq!(
            line(Path::new("/r/br[1]/st*r?/back\\slash/$HOME")).as_deref(),
            Some("/r/br\\[1\\]/st\\*r\\?/back\\\\slash/$$HOME")
        );
        assert_eq!(line(Path::new("/r/trail ")).as_deref(), Some("/r/trail[ ]"));
        assert_eq!(line(Path::new("/r/new\nline")), None);
    }
}
