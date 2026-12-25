//! Text eligibility, full-line segmentation and full-word tokenisation (spec 检索规则).

use std::collections::BTreeSet;

pub const MAX_FILE_BYTES: usize = 512 * 1024;
pub const MAX_LINE_CHARS: usize = 3200;
pub const MAX_SEGMENT_LINES: usize = 80;
pub const MAX_SEGMENT_CHARS: usize = 3200;
/// Stored in every repo state document; a change forces whole-repo replacement.
pub const RULES: &str = "token-v1";

/// Why one file produced no searchable segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    UnreadablePath,
    TooLarge,
    Binary,
    NonUtf8,
    LongLine,
}

impl Skip {
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::UnreadablePath => "unreadable_path",
            Skip::TooLarge => "too_large",
            Skip::Binary => "binary",
            Skip::NonUtf8 => "non_utf8",
            Skip::LongLine => "long_line",
        }
    }
}

#[derive(Debug)]
pub struct Segment {
    pub path: String,
    pub blob_oid: String,
    pub start_line: u32,
    pub end_line: u32,
    pub lang: &'static str,
    pub is_test: bool,
    pub tokens: Vec<String>,
    pub snippet: String,
}

/// Splits a file into segments of at most 80 lines and 3,200 characters, preserving line
/// endings and line numbers. Excluded files return the recorded reason.
pub fn segments(path: &str, blob_oid: &str, data: &[u8]) -> Result<Vec<Segment>, Skip> {
    if path.is_empty() || path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(Skip::UnreadablePath);
    }
    if data.len() > MAX_FILE_BYTES {
        return Err(Skip::TooLarge);
    }
    if data.contains(&0) {
        return Err(Skip::Binary);
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return Err(Skip::NonUtf8);
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.iter().any(|l| line_chars(l) > MAX_LINE_CHARS) {
        return Err(Skip::LongLine);
    }
    let lang = detect_lang(path);
    let is_test = is_test_path(path);
    let mut out = Vec::new();
    let mut start = 1usize;
    let mut buf = String::new();
    let mut n_lines = 0usize;
    let mut n_chars = 0usize;
    let flush = |start: usize, n_lines: usize, buf: &str, out: &mut Vec<Segment>| {
        if n_lines == 0 {
            return;
        }
        out.push(Segment {
            path: path.to_owned(),
            blob_oid: blob_oid.to_owned(),
            start_line: start as u32,
            end_line: (start + n_lines - 1) as u32,
            lang,
            is_test,
            tokens: unique_tokens(buf),
            snippet: buf.to_owned(),
        });
    };
    for (i, line) in lines.iter().enumerate() {
        let chars = line_chars(line);
        if n_lines > 0 && (n_lines + 1 > MAX_SEGMENT_LINES || n_chars + chars > MAX_SEGMENT_CHARS) {
            flush(start, n_lines, &buf, &mut out);
            start = i + 1;
            buf.clear();
            n_lines = 0;
            n_chars = 0;
        }
        buf.push_str(line);
        n_lines += 1;
        n_chars += chars;
    }
    flush(start, n_lines, &buf, &mut out);
    Ok(out)
}

fn line_chars(line: &str) -> usize {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.chars().count()
}

/// Full words keep letters, digits and `_`, folded to lower case. Everything else separates.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn unique_tokens(text: &str) -> Vec<String> {
    tokens(text)
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The lower-cased full-word terms the query asks for, deduplicated.
pub fn query_tokens(query: &str) -> Vec<String> {
    tokens(query)
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Extension-based language names for the first-round languages; anything else is `text`.
pub fn detect_lang(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => "rust",
        Some("py") => "python",
        Some("go") => "go",
        Some("java") => "java",
        Some("js" | "mjs" | "cjs" | "jsx") => "javascript",
        Some("ts") => "typescript",
        Some("tsx") => "tsx",
        _ => "text",
    }
}

fn is_test_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    if parts
        .iter()
        .take(parts.len().saturating_sub(1))
        .any(|p| matches!(*p, "test" | "tests" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    let name = parts.last().copied().unwrap_or(path);
    name.starts_with("test_")
        || name.ends_with("_test.go")
        || name.ends_with(".test.js")
        || name.ends_with(".test.ts")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.js")
        || name.ends_with(".spec.ts")
        || name.ends_with(".spec.tsx")
}

/// All ancestor directory prefixes of `path`, plus the path itself, for segment-wise filtering.
pub fn path_prefix_terms(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for part in path.split('/') {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        out.push(cur.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_keep_underscores_digits_and_fold_case() {
        assert_eq!(
            tokens("// E_0042_00_07 XE_0042_00_07Y e_0042_00_07"),
            ["e_0042_00_07", "xe_0042_00_07y", "e_0042_00_07"]
        );
    }

    #[test]
    fn splitting_respects_line_and_char_budgets() {
        let mut text = String::new();
        for i in 1..=81 {
            text.push_str(&format!("line {i} E_0042_00_07\n"));
        }
        let segs = segments("a.txt", "oid", text.as_bytes()).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!((segs[0].start_line, segs[0].end_line), (1, 80));
        assert_eq!((segs[1].start_line, segs[1].end_line), (81, 81));
        assert_eq!(segs[1].snippet, "line 81 E_0042_00_07\n");
        assert!(segs[0].tokens.iter().any(|t| t == "e_0042_00_07"));
        assert!(segs[0].tokens.iter().all(|t| t != "81"));
        assert!(segs[1].tokens.contains(&"e_0042_00_07".to_owned()));
    }

    #[test]
    fn exclusions_cover_binary_utf8_size_and_long_lines() {
        let big = vec![b'a'; MAX_FILE_BYTES + 1];
        assert_eq!(segments("a", "o", &big).unwrap_err(), Skip::TooLarge);
        assert_eq!(segments("a", "o", b"ok\0bin").unwrap_err(), Skip::Binary);
        assert_eq!(segments("a", "o", b"\xff\xfe").unwrap_err(), Skip::NonUtf8);
        let long = "x".repeat(MAX_LINE_CHARS + 1);
        assert_eq!(
            segments("a", "o", long.as_bytes()).unwrap_err(),
            Skip::LongLine
        );
    }
}
