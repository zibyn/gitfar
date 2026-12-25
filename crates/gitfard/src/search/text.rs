//! Text eligibility, syntax/line segmentation and full-word tokenisation (spec 检索规则).

use std::collections::BTreeSet;
use std::ops::Range;

use crate::search::syntax;

pub const MAX_FILE_BYTES: usize = 512 * 1024;
pub const MAX_LINE_CHARS: usize = 3200;
pub const MAX_SEGMENT_LINES: usize = 80;
pub const MAX_SEGMENT_CHARS: usize = 3200;
/// Stored in every repo state document; a change forces whole-repo replacement.
pub const RULES: &str = "words-v4";
/// Rule marker for an index that also stores the optional `tri` field.
pub const TRIGRAM_RULES: &str = "words-v4+tri";

/// Rule identifier matching a schema's trigram capability.
pub fn rules(trigrams: bool) -> &'static str {
    if trigrams {
        TRIGRAM_RULES
    } else {
        RULES
    }
}

/// Anything that is not a plain identifier segment cannot name a definition owner.
fn is_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// Parses `name`, `Owner.name` or `Owner::name` into `(name, direct_owner)`.
pub fn definition_query(query: &str) -> Option<(String, Option<String>)> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let normalized = query.replace("::", ".");
    let parts: Vec<&str> = normalized.split('.').collect();
    if parts.iter().any(|p| p.is_empty() || !is_identifier(p)) {
        return None;
    }
    let name = parts.last()?.to_string();
    let owner = if parts.len() >= 2 {
        Some(parts[parts.len() - 2].to_string())
    } else {
        None
    };
    Some((name, owner))
}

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
    /// Definition name and direct owner when this segment belongs to a definition range.
    pub symbol: Option<String>,
    pub owner: Option<String>,
    /// Leading doc comment text carried by the definition's first segment.
    pub doc: Option<String>,
    /// True only for the first segment of an extracted definition.
    pub is_definition: bool,
}

/// All searchable segments of one eligible file, plus whether part of its syntax was
/// unreliable and therefore only lexically covered.
#[derive(Debug)]
pub struct FileSegments {
    pub segments: Vec<Segment>,
    pub syntax_fallback: bool,
}

struct Line {
    start: usize,
    end: usize,
    /// Characters excluding line endings, used for the single-line limit.
    chars: usize,
    /// Characters including line endings, used for the segment budget.
    size: usize,
}

fn line_index(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = start + chunk.len();
        out.push(Line {
            start,
            end,
            chars: line_chars(chunk),
            size: chunk.chars().count(),
        });
        start = end;
    }
    out
}

/// Greedy full-line chunks within the 80-line and 3,200-character segment budgets.
fn chunk_ranges(lines: &[Line], range: Range<usize>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut first = range.start;
    while first < range.end {
        let mut last = first;
        let mut chars = 0usize;
        while last < range.end {
            let n_lines = last - first + 1;
            let line_chars = lines[last].size;
            if n_lines > MAX_SEGMENT_LINES || chars + line_chars > MAX_SEGMENT_CHARS {
                break;
            }
            chars += line_chars;
            last += 1;
        }
        if last == first {
            last = first + 1;
        }
        out.push((first, last));
        first = last;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn push_line_segments(
    out: &mut Vec<Segment>,
    text: &str,
    lines: &[Line],
    range: Range<usize>,
    path: &str,
    blob_oid: &str,
    lang: &'static str,
    is_test: bool,
) {
    for (first, last) in chunk_ranges(lines, range) {
        let snippet = &text[lines[first].start..lines[last - 1].end];
        out.push(Segment {
            path: path.to_owned(),
            blob_oid: blob_oid.to_owned(),
            start_line: first as u32 + 1,
            end_line: last as u32,
            lang,
            is_test,
            tokens: unique_tokens(snippet),
            snippet: snippet.to_owned(),
            symbol: None,
            owner: None,
            doc: None,
            is_definition: false,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn push_definition_segments(
    out: &mut Vec<Segment>,
    text: &str,
    lines: &[Line],
    range: Range<usize>,
    definition: &syntax::Definition,
    path: &str,
    blob_oid: &str,
    lang: &'static str,
    path_is_test: bool,
) {
    for (index, (first, last)) in chunk_ranges(lines, range).into_iter().enumerate() {
        let snippet = &text[lines[first].start..lines[last - 1].end];
        let is_first = index == 0;
        out.push(Segment {
            path: path.to_owned(),
            blob_oid: blob_oid.to_owned(),
            start_line: first as u32 + 1,
            end_line: last as u32,
            lang,
            is_test: path_is_test || definition.is_test,
            tokens: unique_tokens(snippet),
            snippet: snippet.to_owned(),
            symbol: Some(definition.name.clone()),
            owner: definition.owner.clone(),
            doc: if is_first {
                definition.doc.clone()
            } else {
                None
            },
            is_definition: is_first,
        });
    }
}

/// Splits a file into segments of at most 80 lines and 3,200 characters (including line
/// endings), preserving line endings and line numbers. Extracted definitions use syntax/line
/// ranges and the remaining lines are filled lexically. Excluded files return the recorded reason.
pub fn segments(path: &str, blob_oid: &str, data: &[u8]) -> Result<FileSegments, Skip> {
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
    let lines = line_index(text);
    if lines.iter().any(|l| l.chars > MAX_LINE_CHARS) {
        return Err(Skip::LongLine);
    }
    let lang = detect_lang(path);
    let path_is_test = is_test_path(path);
    let mut syntax_fallback = false;
    let mut definitions = Vec::new();
    if let Some(extraction) = syntax::extract(lang, text) {
        syntax_fallback = extraction.unreliable;
        definitions = extraction.definitions;
    }
    definitions.sort_by_key(|d| (d.start_line, d.end_line, d.start_byte));
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for definition in definitions {
        let start = (definition.start_line as usize).saturating_sub(1);
        let end = (definition.end_line as usize).saturating_sub(1);
        if start >= lines.len() || end >= lines.len() || start > end {
            continue;
        }
        if start < cursor {
            // Full-line segments cannot represent partially overlapping definitions without
            // guessing; keep the earlier range and mark definition coverage incomplete.
            syntax_fallback = true;
            continue;
        }
        push_line_segments(
            &mut out,
            text,
            &lines,
            cursor..start,
            path,
            blob_oid,
            lang,
            path_is_test,
        );
        push_definition_segments(
            &mut out,
            text,
            &lines,
            start..end + 1,
            &definition,
            path,
            blob_oid,
            lang,
            path_is_test,
        );
        cursor = end + 1;
    }
    push_line_segments(
        &mut out,
        text,
        &lines,
        cursor..lines.len(),
        path,
        blob_oid,
        lang,
        path_is_test,
    );
    Ok(FileSegments {
        segments: out,
        syntax_fallback,
    })
}

fn line_chars(line: &str) -> usize {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.chars().count()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Full words keep letters, digits and `_`, folded to lower case. Everything else separates.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if is_word_char(c) {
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

/// At most this many query windows are sampled for the trigram prefilter.
pub const QUERY_TRIGRAM_SAMPLE: usize = 16;

/// Overlapping three-scalar-value windows of `text`, preserving case, punctuation, spaces and
/// newlines in original order.
fn char_windows(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 3 {
        return Vec::new();
    }
    chars.windows(3).map(|w| w.iter().collect()).collect()
}

/// Unique case-sensitive character trigrams of one indexed snippet.
pub fn trigrams(text: &str) -> Vec<String> {
    char_windows(text)
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Up to [`QUERY_TRIGRAM_SAMPLE`] evenly sampled windows of the query, deduplicated in sampled
/// order. A query of exactly three scalar values yields its single window.
pub fn query_trigrams(query: &str) -> Vec<String> {
    let windows = char_windows(query);
    let n = windows.len();
    if n == 0 {
        return Vec::new();
    }
    let picked: Vec<String> = if n <= QUERY_TRIGRAM_SAMPLE {
        windows
    } else {
        let last = n - 1;
        (0..QUERY_TRIGRAM_SAMPLE)
            .map(|i| windows[i * last / (QUERY_TRIGRAM_SAMPLE - 1)].clone())
            .collect()
    };
    let mut seen = BTreeSet::new();
    picked
        .into_iter()
        .filter(|gram| seen.insert(gram.clone()))
        .collect()
}

/// Full-word terms a `literal` query can safely use as its prefilter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiteralTerms {
    /// Lower-cased full words bounded by non-word characters on both sides inside the query.
    pub required: Vec<String>,
    /// Lower-cased full words touching a query edge; optional score boosts only.
    pub boost: Vec<String>,
    /// The entire raw query is one complete full word.
    pub single_word: bool,
}

/// Splits a literal query with the same full-word boundaries and case folding as [`tokens`],
/// preserving outer whitespace as boundary evidence instead of trimming the query.
pub fn literal_terms(query: &str) -> LiteralTerms {
    let mut required = BTreeSet::new();
    let mut boost = BTreeSet::new();
    let mut run: Option<(usize, String)> = None;
    let len = query.len();
    for (idx, c) in query.char_indices() {
        if is_word_char(c) {
            match &mut run {
                Some((_, word)) => word.extend(c.to_lowercase()),
                None => run = Some((idx, c.to_lowercase().collect())),
            }
        } else if let Some((start, word)) = run.take() {
            classify_literal_word(start, idx, len, word, &mut required, &mut boost);
        }
    }
    if let Some((start, word)) = run {
        classify_literal_word(start, len, len, word, &mut required, &mut boost);
    }
    LiteralTerms {
        required: required.into_iter().collect(),
        boost: boost.into_iter().collect(),
        single_word: !query.is_empty() && query.chars().all(is_word_char),
    }
}

fn classify_literal_word(
    start: usize,
    end: usize,
    len: usize,
    word: String,
    required: &mut BTreeSet<String>,
    boost: &mut BTreeSet<String>,
) {
    if start > 0 && end < len {
        required.insert(word);
    } else {
        boost.insert(word);
    }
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

fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
    )
}

/// One raw identifier or Han run: a full word (non-Han only) plus ordered subwords.
struct WordChunk {
    full: Option<String>,
    subwords: Vec<String>,
    han: bool,
}

/// Splits an identifier on camel-case, letter/digit and underscore boundaries. Acronyms stay
/// whole (`HTTPClient` -> `http client`) and digits are kept (`V2` -> `v 2`).
fn split_identifier(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| chars[j]);
        let next = chars.get(i + 1);
        let boundary = match prev {
            Some(p) => {
                (p.is_lowercase() && c.is_uppercase())
                    || (!p.is_numeric() && c.is_numeric())
                    || (p.is_numeric() && !c.is_numeric())
                    || (p.is_uppercase()
                        && c.is_uppercase()
                        && next.is_some_and(|n| n.is_lowercase()))
            }
            None => false,
        };
        if boundary && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn word_chunks(text: &str) -> Vec<WordChunk> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if is_han(c) {
            let start = i;
            while i < chars.len() && is_han(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            let mut subwords = Vec::new();
            if run.len() == 1 {
                subwords.push(run[0].to_string());
            } else {
                for pair in run.windows(2) {
                    subwords.push(pair.iter().collect());
                }
            }
            out.push(WordChunk {
                full: None,
                subwords,
                han: true,
            });
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len()
                && !is_han(chars[i])
                && (chars[i].is_alphanumeric() || chars[i] == '_')
            {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let full = raw.to_lowercase();
            let mut subwords = Vec::new();
            for segment in raw.split('_') {
                if !segment.is_empty() {
                    subwords.extend(split_identifier(segment));
                }
            }
            if subwords.is_empty() {
                subwords.push(full.clone());
            }
            out.push(WordChunk {
                full: Some(full),
                subwords,
                han: false,
            });
        } else {
            i += 1;
        }
    }
    out
}

/// Index text for the words fields: full words and ordered subwords (Han runs contribute
/// adjacent bigrams), joined by spaces for the built-in whitespace tokenizer. Positions follow
/// the order here, so the name field phrase queries stay aligned with query-time subwords.
pub fn words_index_text(text: &str) -> String {
    let mut out = Vec::new();
    for chunk in word_chunks(text) {
        if chunk.han {
            out.extend(chunk.subwords);
            continue;
        }
        let Some(full) = chunk.full else {
            continue;
        };
        let single = chunk.subwords.len() == 1 && chunk.subwords[0] == full;
        out.push(full);
        if !single {
            out.extend(chunk.subwords);
        }
    }
    out.join(" ")
}

/// Query/index terms for `words`: full words and subwords (including Han bigrams), deduplicated
/// in first-seen order.
pub fn word_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for chunk in word_chunks(text) {
        if chunk.han {
            for token in chunk.subwords {
                if seen.insert(token.clone()) {
                    out.push(token);
                }
            }
            continue;
        }
        if let Some(full) = chunk.full {
            if seen.insert(full.clone()) {
                out.push(full);
            }
        }
        for token in chunk.subwords {
            if seen.insert(token.clone()) {
                out.push(token);
            }
        }
    }
    out
}

/// Ordered name subwords for the phrase boost: 2 to 5 unexpanded tokens from non-Han words.
pub fn phrase_tokens(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for chunk in word_chunks(text) {
        if chunk.han {
            return None;
        }
        out.extend(chunk.subwords);
    }
    ((2..=5).contains(&out.len())).then_some(out)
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
        let file = segments("a.txt", "oid", text.as_bytes()).unwrap();
        let segs = file.segments;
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
