//! `words` business-question search, glossary fallback and `auto` routing over HTTP
//! `search_code`: routes, concept thresholds, ordering and output budgets.

mod support;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const REPO: &str = "example.com/acme/refunds";

fn billing_fixture(glossary: &[(&str, &[&str])]) -> Fixture {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/billing.rs",
            b"pub fn refund_failure_retry() {\n\
              \x20   // Retry the refund when payment fails.\n\
              \x20   let refund = 1;\n\
              \x20   retry();\n\
              }\n",
        ),
        (
            "src/refund_only.rs",
            b"pub fn refund_only() {\n    let refund = 1;\n}\n",
        ),
        (
            "src/retry_only.rs",
            b"pub fn retry_only() {\n    retry();\n}\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO])
        .search_repos(Some(&[REPO]))
        .glossary(glossary);
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn refund_problem_uses_glossary_only_after_zero_hits() {
    let fx = billing_fixture(&[]);
    fx.warm(GOOD_TOKEN, REPO).await;

    // Without a glossary the Chinese business question has no strict code match.
    let before = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款失败如何重试"}))
        .await;
    assert_eq!(before["diagnostics"]["route"], "words", "{before}");
    assert_eq!(before["hits"], json!([]), "{before}");
    assert_eq!(before["diagnostics"]["warnings"], json!([]), "{before}");

    // Adding the glossary is a query-time change; no reindex is needed.
    let mut fx = fx;
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO])
        .search_repos(Some(&[REPO]))
        .glossary(&[("refund", &["退款"]), ("retry", &["重试"])]);
    fx.reload(spec);

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款失败如何重试"}))
        .await;
    assert_eq!(r["diagnostics"]["route"], "words", "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["glossary_concepts_only"]),
        "{r}"
    );
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        1,
        "only the segment with both concepts matches: {r}"
    );
    assert_eq!(hits[0]["path"], "src/billing.rs", "{r}");
    let snippet = hits[0]["snippet"].as_str().unwrap();
    assert!(
        snippet.contains("refund") && snippet.contains("retry"),
        "{r}"
    );
}

const DUP_REPO: &str = "example.com/acme/dup";
const AUTO_REPO: &str = "example.com/acme/auto";

fn auto_fixture() -> Fixture {
    let files: Vec<(&str, &[u8])> = vec![(
        "src/billing.rs",
        b"// get HTTP client v 2 helper\n\
          // Billing missing words here\n\
          pub struct Billing;\n\
          impl Billing {\n\
          \x20   pub fn refund() {\n\
          \x20       let refund = 1;\n\
          \x20       let retry = 2;\n\
          \x20       let retry_value = 3;\n\
          \x20   }\n\
          }\n",
    )];
    let repos: Vec<support::RepoSpec<'_>> = vec![(AUTO_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[AUTO_REPO]).search_repos(Some(&[AUTO_REPO]));
    Fixture::new(&repos, spec)
}
const COPY_REPO: &str = "example.com/acme/copy";
const PREF_REPO: &str = "example.com/acme/pref";
const POSTPONE_REPO: &str = "example.com/acme/postpone";

#[tokio::test]
async fn words_prefer_multipliers_and_same_file_postponement() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/impl.rs",
            b"pub fn refund_retry() { let refund = 1; let retry = 2; let value = 3; }\n",
        ),
        (
            // The test doc has a higher raw BM25 score (repeated name and body occurrences), so
            // only the default implementation preference factor makes the implementation win.
            "tests/case_test.rs",
            b"pub fn refund_retry_refund_retry() { let refund = 1; let refund = 2; let retry = 3; let retry = 4; }\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(PREF_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[PREF_REPO]).search_repos(Some(&[PREF_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, PREF_REPO).await;

    let implementation = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words"}),
        )
        .await;
    let hits = implementation["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{implementation}");
    assert_eq!(
        hits[0]["path"], "src/impl.rs",
        "default prefers implementation (test *0.55): {implementation}"
    );
    assert_eq!(hits[1]["path"], "tests/case_test.rs", "{implementation}");

    let tests = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words", "prefer": "tests"}),
        )
        .await;
    let hits = tests["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{tests}");
    assert_eq!(
        hits[0]["path"], "tests/case_test.rs",
        "prefer=tests multiplies test hits by 1.8: {tests}"
    );
    assert_eq!(hits[1]["path"], "src/impl.rs", "{tests}");

    // Same-file later segments are postponed, not dropped.
    let mut two = String::new();
    for i in 0..160 {
        two.push_str(&format!("let filler_{i:03} = \"refund retry\";\n"));
    }
    let mut other = String::new();
    for i in 200..280 {
        other.push_str(&format!("let filler_{i:03} = \"refund retry\";\n"));
    }
    let files: Vec<(&str, &[u8])> =
        vec![("src/a.rs", two.as_bytes()), ("src/z.rs", other.as_bytes())];
    let repos: Vec<support::RepoSpec<'_>> = vec![(POSTPONE_REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[POSTPONE_REPO])
        .search_repos(Some(&[POSTPONE_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, POSTPONE_REPO).await;

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words"}),
        )
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        3,
        "two segments in one file plus another file: {r}"
    );
    assert_eq!(hits[0]["path"], "src/a.rs", "{r}");
    assert_eq!(
        hits[1]["path"], "src/z.rs",
        "low-scored same-file segment postponed: {r}"
    );
    assert_eq!(hits[2]["path"], "src/a.rs", "{r}");
    assert_ne!(hits[0]["start_line"], hits[2]["start_line"], "{r}");

    let top = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words", "k": 1}),
        )
        .await;
    assert_eq!(top["hits"].as_array().unwrap().len(), 1, "{top}");
}
const RANK_REPO: &str = "example.com/acme/rank";

#[tokio::test]
async fn words_token_rules_field_weights_and_phrase_rank() {
    let long_path = format!(
        "{}/refund/retry/notes.rs",
        (0..40)
            .map(|i| format!("dir{i}"))
            .collect::<Vec<_>>()
            .join("/")
    );
    let files: Vec<(&str, &[u8])> = vec![
        ("src/name.rs", b"pub fn refund_retry() {}\n"),
        (
            "src/doc.rs",
            b"/// refund retry guidance\npub fn helper_doc() {}\n",
        ),
        (
            "src/body.rs",
            b"pub fn helper_body() {\n    let refund = 1;\n    let retry = 2;\n}\n",
        ),
        (
            long_path.as_str(),
            b"pub fn helper_path() {\n    let value = 1;\n}\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(RANK_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[RANK_REPO]).search_repos(Some(&[RANK_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, RANK_REPO).await;

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words"}),
        )
        .await;
    let paths: Vec<&str> = r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    let pos = |p: &str| {
        paths
            .iter()
            .position(|x| *x == p)
            .unwrap_or_else(|| panic!("{p} missing: {r}"))
    };
    assert!(
        pos("src/name.rs") < pos("src/doc.rs"),
        "name weight 3 > doc weight 1.2: {r}"
    );
    assert!(
        pos("src/doc.rs") < pos("src/body.rs"),
        "doc weight 1.2 > body weight 1: {r}"
    );
    assert!(
        pos("src/body.rs") < pos(long_path.as_str()),
        "body weight 1 > path weight 0.55: {r}"
    );
}

#[tokio::test]
async fn words_tokenizer_keeps_full_words_subwords_acronyms_digits_and_han_bigrams() {
    const TOK: &str = "example.com/acme/tokens";
    let files: Vec<(&str, &[u8])> = vec![
        ("src/client.rs", b"pub fn getHTTPClientV2() {}\n"),
        (
            "src/han.rs",
            "// 退款失败 handling\npub fn handle() {}\n".as_bytes(),
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(TOK, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[TOK]).search_repos(Some(&[TOK]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, TOK).await;

    for query in [
        "gethttpclientv2",
        "getHTTPClientV2",
        "get http client v 2",
        "http",
        "v2",
        "2",
    ] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "words"}))
            .await;
        assert!(
            r["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["path"] == "src/client.rs"),
            "query {query} must match the indexed identifier: {r}"
        );
    }
    // Acronyms stay whole: `http` is a token, `h` is not.
    let h = fx
        .search_ok(GOOD_TOKEN, json!({"query": "h", "mode": "words"}))
        .await;
    assert_eq!(
        h["hits"],
        json!([]),
        "acronyms are not split into letters: {h}"
    );

    // Han runs use adjacent bigrams; one shared bigram is below the two-concept threshold.
    for query in ["退款失败", "款失"] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "words"}))
            .await;
        assert!(
            r["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["path"] == "src/han.rs"),
            "{query}: {r}"
        );
    }
    let miss = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款成功", "mode": "words"}))
        .await;
    assert_eq!(
        miss["hits"],
        json!([]),
        "only one of three bigrams matches: {miss}"
    );

    // Ordered name subwords: the exact phrase outranks the same words in another order.
    const PHRASE: &str = "example.com/acme/phrase";
    let files: Vec<(&str, &[u8])> = vec![
        ("src/ordered.rs", b"pub fn get_http_client() {}\n"),
        ("src/shuffled.rs", b"pub fn client_http_get() {}\n"),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(PHRASE, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[PHRASE]).search_repos(Some(&[PHRASE]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, PHRASE).await;
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "getHTTPClient", "mode": "words"}),
        )
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{r}");
    assert_eq!(hits[0]["path"], "src/ordered.rs", "phrase boost 1.5: {r}");
}

#[tokio::test]
async fn concept_threshold_requires_two_thirds_and_ignores_filters() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/two.rs",
            b"pub fn two() {\n    let refund = 1;\n    let retry = 2;\n}\n",
        ),
        (
            "src/three.rs",
            b"pub fn three() {\n    let refund = 1;\n    let retry = 2;\n    let cancel = 3;\n}\n",
        ),
        (
            "src/four.rs",
            b"pub fn four() {\n    let refund = 1;\n    let retry = 2;\n    let cancel = 3;\n    let timeout = 4;\n}\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO])
        .search_repos(Some(&[REPO]))
        .glossary(&[
            ("refund", &["退款"]),
            ("retry", &["重试"]),
            ("cancel", &["取消"]),
            ("timeout", &["超时"]),
        ]);
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, REPO).await;

    // 3 concepts -> ceil(2/3 * 3) = 2 must match.
    let three = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "退款重试取消", "mode": "words"}),
        )
        .await;
    let paths: std::collections::BTreeSet<&str> = three["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        std::collections::BTreeSet::from(["src/two.rs", "src/three.rs", "src/four.rs"]),
        "{three}"
    );

    // 4 concepts -> ceil(2/3 * 4) = 3 must match; a path filter cannot substitute a concept.
    let four = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "退款失败重试取消超时", "mode": "words", "path_prefix": "src"}),
        )
        .await;
    let hits = four["hits"].as_array().unwrap();
    let paths: std::collections::BTreeSet<&str> =
        hits.iter().map(|h| h["path"].as_str().unwrap()).collect();
    assert_eq!(
        paths,
        std::collections::BTreeSet::from(["src/three.rs", "src/four.rs"]),
        "two of four concepts must not pass via the path filter: {four}"
    );
}

#[tokio::test]
async fn glossary_strict_hits_never_fall_back_and_empty_concepts_do_not_match_all() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/chinese.rs",
            "// 退款失败如何重试\npub fn guide() {}\n".as_bytes(),
        ),
        ("src/refund.rs", b"pub fn refund() {}\n"),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO])
        .search_repos(Some(&[REPO]))
        .glossary(&[("refund", &["退款"]), ("retry", &["重试"])]);
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, REPO).await;

    // Strict Han bigram matching succeeds, so glossary concepts are not used.
    let strict = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "退款失败如何重试", "mode": "words"}),
        )
        .await;
    assert_eq!(strict["diagnostics"]["warnings"], json!([]), "{strict}");
    let hits = strict["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{strict}");
    assert_eq!(hits[0]["path"], "src/chinese.rs", "{strict}");

    // A question with no tokens must not turn into an empty-concept match-all query.
    let empty = fx
        .search_ok(GOOD_TOKEN, json!({"query": "!!!", "mode": "words"}))
        .await;
    assert_eq!(empty["hits"], json!([]), "{empty}");
}

#[tokio::test]
async fn explicit_mode_never_broadens() {
    let fx = auto_fixture();
    fx.warm(GOOD_TOKEN, AUTO_REPO).await;

    // auto: qualified name -> definition, structured identifier -> token, other -> words.
    let def = fx
        .search_ok(GOOD_TOKEN, json!({"query": "Billing.refund"}))
        .await;
    assert_eq!(def["diagnostics"]["route"], "definition", "{def}");
    assert_eq!(def["diagnostics"]["warnings"], json!([]), "{def}");
    assert_eq!(def["hits"].as_array().unwrap().len(), 1, "{def}");
    assert_eq!(def["hits"][0]["symbol"], "refund", "{def}");

    let token = fx
        .search_ok(GOOD_TOKEN, json!({"query": "retry_value"}))
        .await;
    assert_eq!(token["diagnostics"]["route"], "token", "{token}");
    assert_eq!(token["diagnostics"]["warnings"], json!([]), "{token}");
    assert_eq!(token["hits"].as_array().unwrap().len(), 1, "{token}");

    let words = fx
        .search_ok(GOOD_TOKEN, json!({"query": "refund retry"}))
        .await;
    assert_eq!(words["diagnostics"]["route"], "words", "{words}");
    assert_eq!(words["diagnostics"]["warnings"], json!([]), "{words}");
    assert_eq!(words["hits"].as_array().unwrap().len(), 1, "{words}");

    // Structured identifier with no exact full-word hit: auto falls back to words.
    let fallback = fx
        .search_ok(GOOD_TOKEN, json!({"query": "getHTTPClientV2"}))
        .await;
    assert_eq!(fallback["diagnostics"]["route"], "words", "{fallback}");
    assert_eq!(
        fallback["diagnostics"]["warnings"],
        json!(["auto_fallback"]),
        "{fallback}"
    );
    assert_eq!(fallback["hits"].as_array().unwrap().len(), 1, "{fallback}");

    // Explicit token mode stays token and returns no hits.
    let explicit_token = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "getHTTPClientV2", "mode": "token"}),
        )
        .await;
    assert_eq!(
        explicit_token["diagnostics"]["route"], "token",
        "{explicit_token}"
    );
    assert_eq!(
        explicit_token["diagnostics"]["warnings"],
        json!([]),
        "{explicit_token}"
    );
    assert_eq!(explicit_token["hits"], json!([]), "{explicit_token}");

    // Qualified name with no definition hit: auto falls back to words, explicit definition does not.
    let def_fallback = fx
        .search_ok(GOOD_TOKEN, json!({"query": "Billing.missing"}))
        .await;
    assert_eq!(
        def_fallback["diagnostics"]["route"], "words",
        "{def_fallback}"
    );
    assert_eq!(
        def_fallback["diagnostics"]["warnings"],
        json!(["auto_fallback"]),
        "{def_fallback}"
    );
    assert_eq!(
        def_fallback["hits"].as_array().unwrap().len(),
        1,
        "{def_fallback}"
    );
    let explicit_def = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Billing.missing", "mode": "definition"}),
        )
        .await;
    assert_eq!(
        explicit_def["diagnostics"]["route"], "definition",
        "{explicit_def}"
    );
    assert_eq!(
        explicit_def["diagnostics"]["warnings"],
        json!([]),
        "{explicit_def}"
    );
    assert_eq!(explicit_def["hits"], json!([]), "{explicit_def}");

    // Parentheses and dots never route to literal; they stay within auto's concrete modes.
    for query in ["getHTTPClientV2()", "retry.value", "v2.0"] {
        let r = fx.search_ok(GOOD_TOKEN, json!({"query": query})).await;
        let route = r["diagnostics"]["route"].as_str().unwrap();
        assert!(
            matches!(route, "token" | "definition" | "words"),
            "{query} routed to {route}: {r}"
        );
        assert!(!r.to_string().contains("literal"), "{query}: {r}");
    }
    let paren = fx
        .search_ok(GOOD_TOKEN, json!({"query": "getHTTPClientV2()"}))
        .await;
    assert_eq!(paren["diagnostics"]["route"], "words", "{paren}");
    assert_eq!(paren["diagnostics"]["warnings"], json!([]), "{paren}");
}

#[tokio::test]
async fn aliases_do_not_fill_missing_concepts() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/wrong.rs",
            b"pub fn refund_chargeback() {\n    let refund = 1;\n    let chargeback = 2;\n}\n",
        ),
        (
            "src/right.rs",
            b"pub fn refund_retry() {\n    let refund = 1;\n    let retry = 2;\n}\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO])
        .search_repos(Some(&[REPO]))
        .glossary(&[("refund", &["退款", "chargeback"]), ("retry", &["重试"])]);
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, REPO).await;

    // refund and chargeback are aliases of one concept; retry is still missing in wrong.rs.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款失败如何重试"}))
        .await;
    assert_eq!(r["diagnostics"]["route"], "words", "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["glossary_concepts_only"]),
        "{r}"
    );
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        1,
        "aliases cannot satisfy the second concept: {r}"
    );
    assert_eq!(hits[0]["path"], "src/right.rs", "{r}");
}
const LONG_REPO: &str = "example.com/acme/long-budget";

fn rendered_plain_bytes(resp: &Value) -> usize {
    let mut bytes = 0usize;
    for hit in resp["hits"].as_array().unwrap() {
        let header = format!(
            "{} {}:{}-{} {}\n",
            hit["repo"].as_str().unwrap(),
            hit["path"].as_str().unwrap(),
            hit["start_line"].as_u64().unwrap(),
            hit["end_line"].as_u64().unwrap(),
            hit["resolved_commit"].as_str().unwrap(),
        );
        bytes += header.len();
        let snippet = hit["snippet"].as_str().unwrap();
        bytes += snippet.len();
        if !snippet.ends_with('\n') {
            bytes += 1;
        }
    }
    bytes += 256; // diagnostics footer allowance
    bytes
}

#[tokio::test]
async fn context_budget_keeps_sources() {
    let body = b"pub fn refund_retry() { let refund = 1; let retry = 2; }\n";
    let dup_files: Vec<(&str, &[u8])> =
        vec![("src/a.rs", body.as_slice()), ("src/b.rs", body.as_slice())];
    let copy_files: Vec<(&str, &[u8])> = vec![("src/c.rs", body.as_slice())];

    // Long path prefix (~520 bytes) plus 4-byte scalar filler makes UTF-8 bytes bind before
    // the 12,000 scalar budget once hit headers count toward the 64 KiB plain-text limit.
    let long_dir: String = (0..5)
        .map(|_| "p".repeat(100))
        .collect::<Vec<_>>()
        .join("/");
    let long_data: Vec<Vec<u8>> = (0..80)
        .map(|i| format!("refund retry {i}\n// {}\n", "😀".repeat(120)).into_bytes())
        .collect();
    let long_names: Vec<String> = (0..80).map(|i| format!("{long_dir}/f{i:02}.rs")).collect();
    let long_refs: Vec<(&str, &[u8])> = long_names
        .iter()
        .zip(&long_data)
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();

    let repos: Vec<support::RepoSpec<'_>> = vec![
        (DUP_REPO, &dup_files),
        (COPY_REPO, &copy_files),
        (LONG_REPO, &long_refs),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[DUP_REPO, COPY_REPO, LONG_REPO])
        .search_repos(Some(&[DUP_REPO, COPY_REPO, LONG_REPO]));
    let fx = Fixture::new(&repos, spec);
    for repo in [DUP_REPO, COPY_REPO, LONG_REPO] {
        fx.warm(GOOD_TOKEN, repo).await;
    }

    // Identical bodies collapse within one repo but keep the other repo's source.
    let dedup = fx
        .search_ok(
            GOOD_TOKEN,
            json!({
                "query": "refund retry",
                "mode": "words",
                "repos": [DUP_REPO, COPY_REPO],
                "k": 80
            }),
        )
        .await;
    let hits = dedup["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "one hit per repo: {dedup}");
    let repos_seen: std::collections::BTreeSet<&str> =
        hits.iter().map(|h| h["repo"].as_str().unwrap()).collect();
    assert_eq!(
        repos_seen,
        std::collections::BTreeSet::from([DUP_REPO, COPY_REPO]),
        "{dedup}"
    );
    assert_eq!(
        hits.iter().filter(|h| h["repo"] == DUP_REPO).count(),
        1,
        "duplicate body within one repo collapses: {dedup}"
    );

    // Budget: returning all 80 candidates would exceed 64 KiB of rendered UTF-8 text.
    let budgeted = fx
        .search_ok(
            GOOD_TOKEN,
            json!({
                "query": "refund retry",
                "mode": "words",
                "repos": [LONG_REPO],
                "k": 80
            }),
        )
        .await;
    let hits = budgeted["hits"].as_array().unwrap();
    assert!(!hits.is_empty() && hits.len() < 80, "{budgeted}");
    assert!(
        budgeted["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("context_budget_truncated")),
        "{budgeted}"
    );
    assert!(
        rendered_plain_bytes(&budgeted) <= 64 * 1024,
        "rendered plain text exceeded 64 KiB: {} bytes",
        rendered_plain_bytes(&budgeted)
    );
    for hit in hits {
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(snippet.starts_with("refund retry "), "{hit}");
        assert!(snippet.ends_with('\n'), "whole segment kept: {hit}");
    }
}
