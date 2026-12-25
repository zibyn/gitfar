//! Definition search over HTTP `search_code` and `read`: Rust functions/methods, owners,
//! continuous original text, line numbers and lexical fallback.

mod support;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, TokenSpec, GOOD_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";
const BETA: &str = "example.com/acme/beta";

fn read_text_lines(read: &Value) -> Vec<String> {
    read["text"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(|l| l.split_once('\t').unwrap().1.to_owned())
        .collect()
}

fn segment_chars(snippet: &str) -> usize {
    snippet
        .split_inclusive('\n')
        .map(|line| {
            let line = line.strip_suffix('\n').unwrap_or(line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            line.chars().count()
        })
        .sum()
}

fn long_fixture() -> Fixture {
    let mut src = String::from("pub fn long_lines_fn() {\n");
    for i in 1..=84 {
        src.push_str(&format!("    let long_line_{i} = {i};\n"));
    }
    src.push_str("    let tail = \"TAIL_LINES_TOKEN\";\n");
    src.push_str("}\n");
    src.push('\n');
    src.push_str("pub fn wide_fn() {\n");
    for i in 0..40 {
        src.push_str(&format!("    let wide_{i:02} = \"{}\";\n", "w".repeat(75)));
    }
    src.push_str("    let tail = \"TAIL_WIDE_TOKEN\";\n");
    src.push_str("}\n");
    let data = src.into_bytes();
    let files: Vec<(&str, &[u8])> = vec![("src/long.rs", data.as_slice())];
    let repos: Vec<support::RepoSpec<'_>> = vec![(ALPHA, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn long_function_has_one_definition_and_searchable_tail() {
    let fx = long_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);
    let original = fx.upstream_lines(ALPHA, sha, "src/long.rs");

    for (name, start_line, first_end_max) in
        [("long_lines_fn", 1u64, 80u64), ("wide_fn", 89u64, 122u64)]
    {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": name, "mode": "definition"}))
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{name}: exactly one definition head: {r}");
        let hit = &hits[0];
        assert_eq!(hit["symbol"], name, "{hit}");
        assert_eq!(hit["start_line"], start_line, "{hit}");
        let end = hit["end_line"].as_u64().unwrap();
        assert!(
            end <= first_end_max,
            "{name}: definition head must stop within the first segment budget: {hit}"
        );
        assert_eq!((end - start_line + 1) as usize, {
            let snippet = hit["snippet"].as_str().unwrap();
            snippet.split_inclusive('\n').count()
        });
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(snippet.split_inclusive('\n').count() <= 80, "{hit}");
        assert!(segment_chars(snippet) <= 3200, "{hit}");
        assert!(!snippet.contains("TAIL_LINES_TOKEN"), "{hit}");
        assert!(!snippet.contains("TAIL_WIDE_TOKEN"), "{hit}");
        let expected: Vec<String> = original[start_line as usize - 1..end as usize].to_vec();
        assert_eq!(
            snippet
                .split_inclusive('\n')
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            expected,
            "{hit}"
        );
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                ALPHA,
                sha,
                "src/long.rs",
                Some(start_line as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read["resolved_commit"], sha);
        assert_eq!(read_text_lines(&read), expected, "{hit}");
    }

    for (word, tail_min_line) in [("TAIL_LINES_TOKEN", 81u64), ("TAIL_WIDE_TOKEN", 122u64)] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": word, "mode": "token"}))
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{word}: {r}");
        let hit = &hits[0];
        let start = hit["start_line"].as_u64().unwrap();
        let end = hit["end_line"].as_u64().unwrap();
        assert!(
            start >= tail_min_line,
            "{word} must be in a tail segment: {hit}"
        );
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(snippet.contains(word), "{hit}");
        assert!(snippet.split_inclusive('\n').count() <= 80, "{hit}");
        assert!(segment_chars(snippet) <= 3200, "{hit}");
        assert!(snippet.chars().count() <= 12_000, "{hit}");
        let expected: Vec<String> = original[start as usize - 1..end as usize].to_vec();
        assert_eq!(
            snippet
                .split_inclusive('\n')
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            expected,
            "{hit}"
        );
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                ALPHA,
                sha,
                "src/long.rs",
                Some(start as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read_text_lines(&read), expected, "{hit}");
    }
}

const FALLBACK_ALPHA: &str = "example.com/acme/fallback";
const FALLBACK_BETA: &str = "example.com/acme/broken";

fn fallback_fixture() -> Fixture {
    let sections = b"// FILE_HEAD_MARKER\n\
const TOP: &str = \"TOP_CONST_WORD\";\n\
\n\
fn first_fn() {\n\
    let value = \"FIRST_FN_BODY\";\n\
}\n\
\n\
const BETWEEN: &str = \"BETWEEN_CONST_WORD\";\n\
\n\
pub fn second_fn() {\n\
    let value = \"SECOND_FN_BODY\";\n\
}\n\
\n\
const BOTTOM: &str = \"BOTTOM_CONST_WORD\";\n";
    let ruby = b"UNSUPPORTED_LANG_WORD = \"kept lexically\"\n\
def ruby_fn():\n\
    return \"RUBY_FN_BODY\"\n";
    let broken = b"// BROKEN_FILE_HEAD\n\
const BROKEN_OK_WORD: &str = \"BROKEN_OK_WORD\";\n\
\n\
fn clean_in_broken_file() {\n\
    let _ = \"CLEAN_FN_WORD\";\n\
}\n\
\n\
fn broken_fn() {\n\
    let x = ;\n\
    let y = \"BROKEN_BODY_WORD\";\n\
}\n";
    let repos: support::Repos<'_> = &[
        (
            FALLBACK_ALPHA,
            &[("src/sections.rs", sections), ("src/notes.rb", ruby)],
        ),
        (FALLBACK_BETA, &[("src/broken.rs", broken)]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[FALLBACK_ALPHA, FALLBACK_BETA])
        .search_repos(Some(&[FALLBACK_ALPHA, FALLBACK_BETA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn fallback_keeps_non_function_text() {
    let fx = fallback_fixture();
    fx.warm(GOOD_TOKEN, FALLBACK_ALPHA).await;
    fx.warm(GOOD_TOKEN, FALLBACK_BETA).await;
    let alpha_sha = fx.sha(FALLBACK_ALPHA);
    let sections = fx.upstream_lines(FALLBACK_ALPHA, alpha_sha, "src/sections.rs");
    let alpha = || json!({"repos": [FALLBACK_ALPHA]});

    // Constants around functions and comments at the file edges stay lexically searchable.
    for (word, path, lang) in [
        ("FILE_HEAD_MARKER", "src/sections.rs", "rust"),
        ("TOP_CONST_WORD", "src/sections.rs", "rust"),
        ("BETWEEN_CONST_WORD", "src/sections.rs", "rust"),
        ("BOTTOM_CONST_WORD", "src/sections.rs", "rust"),
        ("UNSUPPORTED_LANG_WORD", "src/notes.rb", "text"),
    ] {
        let mut body = alpha();
        body["query"] = json!(word);
        body["mode"] = json!("token");
        let r = fx.search_ok(GOOD_TOKEN, body).await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{word}: {r}");
        let hit = &hits[0];
        assert_eq!(hit["path"], path, "{word}: {hit}");
        assert_eq!(hit["lang"], lang, "{word}: {hit}");
        assert!(hit["snippet"].as_str().unwrap().contains(word), "{hit}");
        let expected_src = if lang == "rust" {
            &sections
        } else {
            &fx.upstream_lines(FALLBACK_ALPHA, alpha_sha, "src/notes.rb")
        };
        let (start, end, expected) = read_back(&fx, hit);
        assert_eq!(expected, expected_src[start - 1..end].to_vec(), "{hit}");
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                FALLBACK_ALPHA,
                alpha_sha,
                path,
                Some(start as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read_text_lines(&read), expected, "{hit}");

        // None of these non-definition texts is a definition hit, in any supported language.
        let mut def_body = alpha();
        def_body["query"] = json!(word);
        def_body["mode"] = json!("definition");
        let d = fx.search_ok(GOOD_TOKEN, def_body).await;
        assert_eq!(d["hits"], json!([]), "{word}: {d}");
        assert_eq!(d["diagnostics"]["warnings"], json!([]), "{d}");
    }

    // Unsupported languages also stay out of definition results.
    let ruby_def = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "ruby_fn", "mode": "definition", "repos": [FALLBACK_ALPHA]}),
        )
        .await;
    assert_eq!(ruby_def["hits"], json!([]), "{ruby_def}");

    // Valid Rust definitions are still found on the same repo.
    for name in ["first_fn", "second_fn"] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": name, "mode": "definition", "repos": [FALLBACK_ALPHA]}),
            )
            .await;
        assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{name}: {r}");
        assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    }

    // Broken syntax keeps lexical coverage, does not guess the broken definition and warns that
    // definition coverage is incomplete.
    for (word, path) in [
        ("BROKEN_FILE_HEAD", "src/broken.rs"),
        ("BROKEN_OK_WORD", "src/broken.rs"),
        ("CLEAN_FN_WORD", "src/broken.rs"),
        ("BROKEN_BODY_WORD", "src/broken.rs"),
    ] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": word, "mode": "token", "repos": [FALLBACK_BETA]}),
            )
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{word}: {r}");
        assert_eq!(hits[0]["path"], path, "{word}: {hits:?}");
        assert!(
            hits[0]["snippet"].as_str().unwrap().contains(word),
            "{hits:?}"
        );
        let (start, end, expected) = read_back(&fx, &hits[0]);
        assert_eq!(
            expected,
            fx.upstream_lines(FALLBACK_BETA, fx.sha(FALLBACK_BETA), path)[start - 1..end].to_vec(),
            "{hits:?}"
        );
    }

    let broken_def = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "broken_fn", "mode": "definition", "repos": [FALLBACK_BETA]}),
        )
        .await;
    assert_eq!(
        broken_def["hits"],
        json!([]),
        "unreliable node must not be guessed as a definition: {broken_def}"
    );
    assert!(
        broken_def["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")),
        "{broken_def}"
    );

    let clean_def = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "clean_in_broken_file", "mode": "definition", "repos": [FALLBACK_BETA]}),
        )
        .await;
    assert_eq!(
        clean_def["hits"].as_array().unwrap().len(),
        1,
        "reliable definition in a partially broken file remains usable: {clean_def}"
    );
    assert!(
        clean_def["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")),
        "{clean_def}"
    );

    // Token mode is not definition coverage and keeps its warning-free lexical contract.
    let token = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "BROKEN_BODY_WORD", "mode": "token", "repos": [FALLBACK_BETA]}),
        )
        .await;
    assert_eq!(token["diagnostics"]["warnings"], json!([]), "{token}");
}

#[tokio::test]
async fn definition_reads_back_unicode_crlf_and_no_trailing_newline() {
    let crlf = "/// 处理中文注释\r\npub fn crlf_fn() {\r\n    let text = \"中文内容\";\r\n}\r\n";
    let noeol = "pub fn noeol_fn() {\n    let text = \"无末尾换行\";\n}";
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[
            ("src/crlf.rs", crlf.as_bytes()),
            ("src/noeol.rs", noeol.as_bytes()),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    for (name, path, expected_lines) in [
        (
            "crlf_fn",
            "src/crlf.rs",
            vec![
                "/// 处理中文注释\r\n",
                "pub fn crlf_fn() {\r\n",
                "    let text = \"中文内容\";\r\n",
                "}\r\n",
            ],
        ),
        (
            "noeol_fn",
            "src/noeol.rs",
            vec![
                "pub fn noeol_fn() {\n",
                "    let text = \"无末尾换行\";\n",
                "}",
            ],
        ),
    ] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": name, "mode": "definition"}))
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{name}: {r}");
        let hit = &hits[0];
        assert_eq!(hit["path"], path, "{hit}");
        assert_eq!(hit["start_line"], 1, "{hit}");
        assert_eq!(hit["end_line"], expected_lines.len(), "{hit}");
        let expected = expected_lines.join("");
        assert_eq!(hit["snippet"], expected.as_str(), "{hit}");
        assert_eq!(
            fx.upstream_lines(ALPHA, sha, path),
            expected_lines
                .iter()
                .map(|l| (*l).to_owned())
                .collect::<Vec<_>>(),
            "fixture original"
        );
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                ALPHA,
                sha,
                path,
                Some(1),
                Some(expected_lines.len() as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read["resolved_commit"], sha);
        assert_eq!(
            read_text_lines(&read),
            expected_lines
                .iter()
                .map(|l| (*l).to_owned())
                .collect::<Vec<_>>(),
            "{hit}"
        );
    }

    // Full-word search also matches Chinese text without breaking byte/line mapping.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "中文内容", "mode": "token"}))
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["path"], "src/crlf.rs", "{r}");
    assert_eq!(hits[0]["start_line"], 1, "{r}");
    assert_eq!(hits[0]["end_line"], 4, "{r}");
}

#[tokio::test]
async fn test_attribute_and_doc_comments_feed_definition_metadata() {
    let plain = b"/// Plain probe.\npub fn probe() {}\n";
    let attr = b"#[test]\nfn probe() {}\n";
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[
            ("src/plain.rs", plain.as_slice()),
            ("src/attr.rs", attr.as_slice()),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    let implementation = fx
        .search_ok(GOOD_TOKEN, json!({"query": "probe", "mode": "definition"}))
        .await;
    let hits = implementation["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{implementation}");
    assert_eq!(
        hits[0]["path"], "src/plain.rs",
        "default prefers implementation: {implementation}"
    );
    assert_eq!(hits[1]["path"], "src/attr.rs", "{implementation}");
    assert_eq!(
        hits[0]["snippet"], "/// Plain probe.\npub fn probe() {}\n",
        "leading doc comment is part of the definition head: {implementation}"
    );
    assert_eq!(
        hits[1]["snippet"], "#[test]\nfn probe() {}\n",
        "leading test attribute is part of the definition head: {implementation}"
    );
    assert_eq!(
        (hits[0]["start_line"].as_u64(), hits[0]["end_line"].as_u64()),
        (Some(1), Some(2))
    );
    assert_eq!(
        (hits[1]["start_line"].as_u64(), hits[1]["end_line"].as_u64()),
        (Some(1), Some(2))
    );

    let tests = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "probe", "mode": "definition", "prefer": "tests"}),
        )
        .await;
    let hits = tests["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{tests}");
    assert_eq!(
        hits[0]["path"], "src/attr.rs",
        "prefer=tests puts the #[test] definition first: {tests}"
    );
    assert_eq!(hits[1]["path"], "src/plain.rs", "{tests}");
}

const DEFINITION_VISIBLE: &str = "example.com/acme/def-visible";
const DEFINITION_HIDDEN: &str = "example.com/acme/def-hidden";
const DEFINITION_SCOPED_TOKEN: &str = "gfr_def_visible";

fn definition_scope_fixture() -> Fixture {
    let mut files: Vec<(String, Vec<u8>)> = vec![(
        "src/target.rs".to_owned(),
        b"pub fn needle_fn() {}\n".to_vec(),
    )];
    for i in 0..4 {
        let mut src = String::from("pub fn wide_def() {\n");
        for line in 0..39 {
            src.push_str(&format!(
                "    let wide_{i}_{line} = \"{}\";\n",
                "q".repeat(70)
            ));
        }
        src.push_str("}\n");
        files.push((format!("wide/wide{i}.rs"), src.into_bytes()));
    }
    let visible_refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();

    let hidden_data: Vec<Vec<u8>> = (0..90)
        .map(|i| format!("pub fn needle_fn() {{ let _ = {i}; }}\n").into_bytes())
        .collect();
    let hidden_names: Vec<String> = (0..90).map(|i| format!("f{i:02}.rs")).collect();
    let hidden_refs: Vec<(&str, &[u8])> = hidden_names
        .iter()
        .zip(&hidden_data)
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();

    let repos: Vec<support::RepoSpec<'_>> = vec![
        (DEFINITION_VISIBLE, &visible_refs),
        (DEFINITION_HIDDEN, &hidden_refs),
    ];
    let spec = ConfigSpec::new(
        &["example.com/acme"],
        &[DEFINITION_VISIBLE, DEFINITION_HIDDEN],
    )
    .search_repos(Some(&[DEFINITION_VISIBLE, DEFINITION_HIDDEN]))
    .tokens(vec![
        TokenSpec::global(),
        TokenSpec::new(
            "def-visible",
            DEFINITION_SCOPED_TOKEN,
            Some(&[DEFINITION_VISIBLE]),
        ),
    ]);
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn definition_inherits_scope_filtering_and_output_budget() {
    let fx = definition_scope_fixture();
    fx.warm(GOOD_TOKEN, DEFINITION_VISIBLE).await;
    fx.warm(GOOD_TOKEN, DEFINITION_HIDDEN).await;

    // Unscoped corpus: hidden definitions fill the candidate pool.
    let all = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "needle_fn", "mode": "definition", "k": 80}),
        )
        .await;
    let all_hits = all["hits"].as_array().unwrap();
    assert_eq!(all_hits.len(), 80, "{all}");
    assert!(
        all_hits.iter().all(|h| h["repo"] == DEFINITION_HIDDEN),
        "{all}"
    );

    // Scoped token: hidden definitions are filtered before the candidate pool is cut.
    let scoped = fx
        .search_ok(
            DEFINITION_SCOPED_TOKEN,
            json!({"query": "needle_fn", "mode": "definition"}),
        )
        .await;
    let hits = scoped["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{scoped}");
    assert_eq!(hits[0]["repo"], DEFINITION_VISIBLE, "{scoped}");
    assert_eq!(hits[0]["path"], "src/target.rs", "{scoped}");
    assert!(
        !scoped.to_string().contains(DEFINITION_HIDDEN),
        "diagnostics must not leak hidden repos: {scoped}"
    );

    let (status, denied) = fx
        .search(
            DEFINITION_SCOPED_TOKEN,
            json!({"query": "needle_fn", "mode": "definition", "repos": [DEFINITION_HIDDEN]}),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{denied}");
    assert_eq!(denied["error"]["code"], "not_found", "{denied}");
    assert!(!denied.to_string().contains(DEFINITION_HIDDEN), "{denied}");

    // Definition snippets share the 12,000-scalar output budget and skip whole segments.
    let budgeted = fx
        .search_ok(
            DEFINITION_SCOPED_TOKEN,
            json!({"query": "wide_def", "mode": "definition", "k": 4}),
        )
        .await;
    let hits = budgeted["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "{budgeted}");
    let total: usize = hits
        .iter()
        .map(|h| h["snippet"].as_str().unwrap().chars().count())
        .sum();
    assert!(total <= 12_000, "{total}");
    for hit in hits {
        assert_eq!(hit["symbol"], "wide_def", "{hit}");
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(segment_chars(snippet) <= 3200, "{hit}");
    }
    assert_eq!(
        budgeted["diagnostics"]["warnings"],
        json!(["context_budget_truncated"]),
        "{budgeted}"
    );
}

/// Rewrites one repo's persisted state marker to an old rule id and injects a stale chunk that
/// a matched-rule incremental update would otherwise keep.
fn poison_old_rule(cache_dir: &std::path::Path, repo: &str) {
    use tantivy::collector::TopDocs;
    use tantivy::query::TermQuery;
    use tantivy::schema::{IndexRecordOption, TantivyDocument, Value as _};
    use tantivy::{Index, Term};

    let index = Index::open_in_dir(cache_dir.join("search")).unwrap();
    let schema = index.schema();
    let field = |name: &str| schema.get_field(name).unwrap();
    let reader = index.reader().unwrap();
    let searcher = reader.searcher();
    let state_query = TermQuery::new(
        Term::from_field_text(field("kind"), "state"),
        IndexRecordOption::Basic,
    );
    let top = searcher
        .search(&state_query, &TopDocs::with_limit(16).order_by_score())
        .unwrap();
    let mut state = None;
    for (_, addr) in top {
        let doc: TantivyDocument = searcher.doc(addr).unwrap();
        if doc.get_first(field("repo")).and_then(|v| v.as_str()) == Some(repo) {
            state = Some(doc);
            break;
        }
    }
    let old = state.expect("state marker for repo");
    let commit = old
        .get_first(field("commit"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_owned();
    let stats = old
        .get_first(field("stats"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_owned();
    let state_key = format!("state:{}:{repo}", repo.len());
    let chunk_key = format!("file:{}:{repo}:src/stale.rs", repo.len());

    let mut writer = support::open_index_writer(&index, 50_000_000);
    writer.delete_term(Term::from_field_text(field("file_key"), &state_key));
    let mut new_state = TantivyDocument::new();
    new_state.add_text(field("kind"), "state");
    new_state.add_text(field("repo"), repo);
    new_state.add_text(field("file_key"), &state_key);
    new_state.add_text(field("commit"), &commit);
    new_state.add_text(field("rules"), "token-v1");
    new_state.add_text(field("stats"), &stats);
    writer.add_document(new_state).unwrap();

    let mut stale = TantivyDocument::new();
    stale.add_text(field("kind"), "chunk");
    stale.add_text(field("repo"), repo);
    stale.add_text(field("path"), "src/stale.rs");
    stale.add_text(field("file_key"), &chunk_key);
    stale.add_text(field("lang"), "rust");
    stale.add_text(field("tokens"), "stale_rule_word");
    stale.add_text(field("path_prefixes"), "src");
    stale.add_text(field("path_prefixes"), "src/stale.rs");
    stale.add_u64(field("start_line"), 1);
    stale.add_u64(field("end_line"), 1);
    stale.add_text(field("snippet"), "STALE_RULE_WORD\n");
    stale.add_text(field("blob_oid"), "deadbeef");
    stale.add_u64(field("is_test"), 0);
    stale.add_u64(field("is_definition"), 0);
    writer.add_document(stale).unwrap();
    writer.commit().unwrap();
}

#[tokio::test]
async fn rule_mismatch_hides_old_docs_and_triggers_rebuild() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/lib.rs", b"pub fn stable_fn() {}\n")]),
        (BETA, &[("src/b.rs", b"pub fn other_fn() {}\n")]),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let before = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "stable_fn", "mode": "definition", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(before["hits"].as_array().unwrap().len(), 1, "{before}");

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_old_rule(cache_dir, ALPHA))
        .await;

    // Publishing another repo loads a live snapshot that still contains alpha's old-rule docs.
    fx.warm(GOOD_TOKEN, BETA).await;

    // Old-rule docs are never mixed with the current rule set, even inside a live snapshot.
    let stale = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "STALE_RULE_WORD", "mode": "token", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(stale["hits"], json!([]), "{stale}");
    assert_eq!(stale["diagnostics"]["coverage"], "not_ready", "{stale}");
    let old_definition = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "stable_fn", "mode": "definition", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(old_definition["hits"], json!([]), "{old_definition}");

    // Reconciliation sees the rule change and rebuilds the whole repo with current rules.
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.cache.schedule_search_repo(ALPHA);
    fx.cache.search_index().wait_idle().await;
    let stale = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "STALE_RULE_WORD", "mode": "token", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(stale["hits"], json!([]), "{stale}");
    assert_eq!(stale["diagnostics"]["coverage"], "ready", "{stale}");
    let rebuilt = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "stable_fn", "mode": "definition", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(rebuilt["hits"].as_array().unwrap().len(), 1, "{rebuilt}");
    assert_eq!(rebuilt["diagnostics"]["coverage"], "ready", "{rebuilt}");
    assert_eq!(rebuilt["diagnostics"]["warnings"], json!([]), "{rebuilt}");
}

#[tokio::test]
async fn stale_index_schema_is_rebuilt() {
    let repos: support::Repos<'_> = &[(ALPHA, &[("src/lib.rs", b"pub fn rebuilt_fn() {}\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(repos, spec);

    // Simulate a persisted index from the previous schema/rules generation.
    let mut builder = tantivy::schema::Schema::builder();
    builder.add_text_field("repo", tantivy::schema::STRING);
    builder.add_text_field("kind", tantivy::schema::STRING);
    let stale_dir = fx.cache_dir.join("search");
    std::fs::create_dir_all(&stale_dir).unwrap();
    tantivy::Index::create_in_dir(&stale_dir, builder.build()).unwrap();

    fx.warm(GOOD_TOKEN, ALPHA).await;
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "rebuilt_fn", "mode": "definition"}),
        )
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["path"], "src/lib.rs", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
}

fn definition_fixture() -> Fixture {
    let alpha_cache = b"use crate::other::ensure_locked;\n\
\n\
// ensure_locked is mentioned in a comment\n\
pub struct RepoCache;\n\
pub struct OtherCache;\n\
\n\
impl RepoCache {\n\
    /// Guards cache mutation.\n\
    pub fn ensure_locked(&self) -> bool {\n\
        self.is_locked()\n\
    }\n\
}\n\
\n\
impl OtherCache {\n\
    pub fn ensure_locked(&self) -> bool {\n\
        true\n\
    }\n\
}\n\
\n\
pub trait Cache {\n\
    fn ensure_locked(&self) -> bool;\n\
}\n\
\n\
fn caller() {\n\
    let _ = ensure_locked();\n\
    let _ = RepoCache::ensure_locked;\n\
}\n";
    let beta_case = b"pub struct CaseCache;\n\
\n\
impl CaseCache {\n\
    pub fn Ensure_Locked(&self) -> bool {\n\
        true\n\
    }\n\
}\n";
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/cache.rs", alpha_cache)]),
        (BETA, &[("src/case.rs", beta_case)]),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    Fixture::new(repos, spec)
}

fn read_back(fx: &Fixture, hit: &Value) -> (usize, usize, Vec<String>) {
    let repo = hit["repo"].as_str().unwrap();
    let sha = hit["resolved_commit"].as_str().unwrap();
    let path = hit["path"].as_str().unwrap();
    let start = hit["start_line"].as_u64().unwrap() as usize;
    let end = hit["end_line"].as_u64().unwrap() as usize;
    let expected: Vec<String> = fx.upstream_lines(repo, sha, path)[start - 1..end].to_vec();
    let snippet: Vec<String> = hit["snippet"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(str::to_owned)
        .collect();
    assert_eq!(
        snippet, expected,
        "snippet must be continuous source lines: {hit}"
    );
    (start, end, expected)
}

#[tokio::test]
async fn qualified_rust_definition_excludes_calls() {
    let fx = definition_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    let bare = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "ensure_locked", "mode": "definition"}),
        )
        .await;
    assert_eq!(bare["diagnostics"]["route"], "definition", "{bare}");
    assert_eq!(bare["diagnostics"]["coverage"], "ready", "{bare}");
    let hits = bare["hits"].as_array().unwrap();
    let coords: Vec<(&str, &str, u64, u64, &str)> = hits
        .iter()
        .map(|h| {
            (
                h["repo"].as_str().unwrap(),
                h["path"].as_str().unwrap(),
                h["start_line"].as_u64().unwrap(),
                h["end_line"].as_u64().unwrap(),
                h["symbol"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        coords,
        vec![
            (ALPHA, "src/cache.rs", 8, 11, "ensure_locked"),
            (ALPHA, "src/cache.rs", 15, 17, "ensure_locked"),
            (BETA, "src/case.rs", 4, 6, "Ensure_Locked"),
        ],
        "both owners hit by bare name; exact case ranks before folded: {bare}"
    );
    for hit in hits {
        assert_eq!(
            hit["resolved_commit"],
            fx.sha(hit["repo"].as_str().unwrap()),
            "{hit}"
        );
        assert_eq!(hit["lang"], "rust", "{hit}");
        let (start, end, expected) = read_back(&fx, hit);
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                hit["repo"].as_str().unwrap(),
                hit["resolved_commit"].as_str().unwrap(),
                hit["path"].as_str().unwrap(),
                Some(start as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read["resolved_commit"], hit["resolved_commit"]);
        assert_eq!(read_text_lines(&read), expected, "{hit}");
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(!snippet.contains("let _ = ensure_locked();"), "{hit}");
        assert!(
            !snippet.contains("use crate::other::ensure_locked"),
            "{hit}"
        );
    }

    let qualified = |owner: &str, sep: &str| format!("{owner}{sep}ensure_locked");
    for q in [qualified("RepoCache", "."), qualified("RepoCache", "::")] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": q, "mode": "definition"}))
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{q}: {r}");
        assert_eq!(hits[0]["repo"], ALPHA, "{q}: {r}");
        assert_eq!(hits[0]["start_line"], 8, "{q}: {r}");
        assert_eq!(hits[0]["end_line"], 11, "{q}: {r}");
        assert_eq!(hits[0]["symbol"], "ensure_locked", "{q}: {r}");
    }
    let other = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "OtherCache.ensure_locked", "mode": "definition"}),
        )
        .await;
    let hits = other["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{other}");
    assert_eq!(hits[0]["start_line"], 15, "{other}");
    assert_eq!(hits[0]["end_line"], 17, "{other}");

    // The trait signature, import, comment and call are never registered as definitions.
    let names = fx
        .search_ok(GOOD_TOKEN, json!({"query": "caller", "mode": "definition"}))
        .await;
    assert_eq!(names["hits"].as_array().unwrap().len(), 1, "{names}");
    assert_eq!(names["hits"][0]["start_line"], 24, "{names}");

    // Same query in token mode keeps the lexical contract: import, call and declarations.
    let token = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "ensure_locked", "mode": "token"}),
        )
        .await;
    let token_hits = token["hits"].as_array().unwrap();
    assert!(
        token_hits.iter().any(|h| {
            h["path"] == "src/cache.rs"
                && h["snippet"]
                    .as_str()
                    .unwrap()
                    .contains("use crate::other::ensure_locked;")
        }),
        "import line remains lexically searchable: {token}"
    );
    assert!(
        token_hits.iter().any(|h| {
            h["path"] == "src/cache.rs"
                && h["snippet"]
                    .as_str()
                    .unwrap()
                    .contains("let _ = ensure_locked();")
        }),
        "call remains lexically searchable: {token}"
    );
    assert!(
        token_hits.iter().all(|h| h["symbol"].is_null()),
        "token hits keep nullable symbol contract: {token}"
    );
}
