//! Optional case-sensitive character trigrams for explicit `literal` search: indexing switch,
//! narrow prefilter selection, verbatim verification and rebuild/rollback capability handling.

mod support;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const REPO: &str = "example.com/acme/trigram-partial";

fn hit_paths(r: &Value) -> Vec<&str> {
    r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect()
}

fn complete_generations(cache_dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<(u64, String)> = std::fs::read_dir(cache_dir.join("search.generations"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n: u64 = name.strip_prefix("gen-")?.parse().ok()?;
            (e.path().join("meta.json").is_file()).then_some((n, name))
        })
        .collect();
    names.sort_by_key(|(n, _)| *n);
    names.into_iter().map(|(_, name)| name).collect()
}

fn link_generation(cache_dir: &std::path::Path) -> String {
    std::fs::read_link(cache_dir.join("search"))
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn trigram_fixture(repo: &str, files: &[(&str, &[u8])]) -> Fixture {
    let repos: Vec<support::RepoSpec<'_>> = vec![(repo, files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[repo])
        .search_repos(Some(&[repo]))
        .search_extra("trigrams = true");
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn partial_identifier_requires_tri() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/caller.txt",
            b"fn call() {\n    client.refund(amount);\n}\n",
        ),
        (
            "src/wrong_case.txt",
            b"fn call() {\n    Client.Refund(amount);\n}\n",
        ),
    ];
    let fx = trigram_fixture(REPO, &files);
    fx.warm(GOOD_TOKEN, REPO).await;

    // No bounded internal full word: the case-sensitive trigrams locate the exact substring.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    assert_eq!(r["diagnostics"]["route"], "literal", "{r}");
    assert_eq!(hit_paths(&r), ["src/caller.txt"], "{r}");
    assert!(
        r["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("client.refund("),
        "{r}"
    );

    // Case stays significant: the differently cased occurrence is not returned.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "lient.Re", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/wrong_case.txt"], "{r}");
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal"}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/caller.txt"], "{r}");

    // A three-character query has exactly one window and still filters and verifies.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "ref", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/caller.txt"], "{r}");

    // Fewer than three Unicode scalar values cannot form a window: explicit capability hint.
    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "xe", "mode": "literal"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{r}");
    assert_eq!(r["error"]["code"], "invalid_argument", "{r}");
    let message = r["error"]["message"].as_str().unwrap().to_lowercase();
    assert!(message.contains("trigram"), "{r}");
    assert!(message.contains('3'), "{r}");
    assert!(message.contains("single-repo"), "{r}");
    assert!(message.contains("grep -f"), "{r}");

    // A complete short word keeps the `token` suggestion.
    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "id", "mode": "literal"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{r}");
    let message = r["error"]["message"].as_str().unwrap().to_lowercase();
    assert!(message.contains("token"), "{r}");
    assert!(message.contains('3'), "{r}");
}

const VERIFY_REPO: &str = "example.com/acme/trigram-verify";

#[tokio::test]
async fn distant_grams_are_not_a_literal() {
    let long_query = "uv".to_owned() + &"0123456789".repeat(30) + "wz";
    let long_exact = format!("let q = {long_query};\n");
    // Every trigram of the long query, scattered so the term filter passes but no literal does.
    let long_distant = format!(
        "let d = {};\n",
        long_query
            .chars()
            .collect::<Vec<_>>()
            .windows(3)
            .map(|w| w.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(" ")
    );
    // Every distinct trigram of `abcabcabc` is present without the contiguous query.
    let repeat_query = "abcabcabc";
    let files: Vec<(&str, &[u8])> = vec![
        ("src/literal.txt", b"let s = abcdef;\n"),
        ("src/distant.txt", b"let s = abcXXbcdXXcdeXXdef;\n"),
        ("src/repeat.txt", b"let s = abcabcabc;\n"),
        ("src/repeat_short.txt", b"let s = abcabc;\n"),
        ("src/repeat_distant.txt", b"let s = abcXXbcaXXcab;\n"),
        ("src/han.txt", "let 客户退款失败(重试) = true;\n".as_bytes()),
        (
            "src/han_case.txt",
            "let 客户退款失敗(重试) = true;\n".as_bytes(),
        ),
        ("src/newline.txt", b"call(alpha.\nbeta());\n"),
        ("src/long_exact.txt", long_exact.as_bytes()),
        ("src/long_distant.txt", long_distant.as_bytes()),
    ];
    let fx = trigram_fixture(VERIFY_REPO, &files);
    fx.warm(GOOD_TOKEN, VERIFY_REPO).await;

    // Both docs contain all four trigrams, so the term prefilter passes both; only the exact
    // contiguous occurrence survives verbatim verification.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "abcdef", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/literal.txt"], "{r}");

    // Repeated query trigrams collapse to one term, and verification still needs the full run.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": repeat_query, "mode": "literal"}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/repeat.txt"], "{r}");

    // Han scalar values and mixed ASCII punctuation form case-sensitive trigrams.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款失败(", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/han.txt"], "{r}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "退款失敗(", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/han_case.txt"], "{r}");

    // Newlines and spaces are part of the scalar window sequence.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "alpha.\nbeta(", "mode": "literal"}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/newline.txt"], "{r}");

    // A long query samples at most 16 windows; scattered gram presence is still not a hit.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": long_query, "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&r), ["src/long_exact.txt"], "{r}");
    assert!(
        r["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains(&long_query),
        "{r}"
    );
}

const SWITCH_REPO: &str = "example.com/acme/trigram-switch";

fn switch_spec(trigrams: bool) -> ConfigSpec {
    ConfigSpec::new(&["example.com/acme"], &[SWITCH_REPO])
        .search_repos(Some(&[SWITCH_REPO]))
        .search_extra(if trigrams {
            "trigrams = true"
        } else {
            "trigrams = false"
        })
}

fn rewrite_trigram_option(fx: &Fixture, enabled: bool) {
    let src = std::fs::read_to_string(&fx.config_path).unwrap();
    let updated = if src.contains("trigrams = true") {
        src.replace("trigrams = true", &format!("trigrams = {enabled}"))
    } else if src.contains("trigrams = false") {
        src.replace("trigrams = false", &format!("trigrams = {enabled}"))
    } else {
        panic!("fixture config lacks an explicit trigrams option: {src}");
    };
    std::fs::write(&fx.config_path, updated).unwrap();
    fx.config.reload().unwrap();
}

async fn status(fx: &Fixture) -> Value {
    let (code, text) = fx.admin_nowait("/status").await;
    assert_eq!(code, axum::http::StatusCode::OK, "{text}");
    serde_json::from_str::<Value>(&text).unwrap()["search"].clone()
}

fn metric(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|line| {
            let rest = line.strip_prefix(series)?.strip_prefix(' ')?;
            rest.parse().ok()
        })
        .unwrap_or(0.0)
}

async fn full_word_hits(fx: &Fixture) -> bool {
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal"}),
        )
        .await;
    hit_paths(&r) == ["src/caller.txt"]
}

async fn partial_is_rejected(fx: &Fixture) -> bool {
    let (code, r) = fx
        .search(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    code == axum::http::StatusCode::BAD_REQUEST
        && r["error"]["code"] == "invalid_argument"
        && r["error"]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("trigram")
}

#[tokio::test]
async fn switch_serves_only_ready_schema() {
    let files: Vec<(&str, &[u8])> = vec![(
        "src/caller.txt",
        b"fn call() {\n    client.refund(amount);\n}\n",
    )];
    let repos: Vec<support::RepoSpec<'_>> = vec![(SWITCH_REPO, &files)];
    let spec = switch_spec(false);
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, SWITCH_REPO).await;

    // Default off: the schema has no `tri`; complete internal words work, partial identifiers
    // return the actionable capability hint.
    let initial = status(&fx).await;
    assert_eq!(initial["state"], "ready", "{initial}");
    assert!(
        !initial["rules"].as_str().unwrap().contains("tri"),
        "{initial}"
    );
    let generation_off = initial["generation"].as_str().unwrap().to_owned();
    assert_eq!(initial["rollback_available"], false, "{initial}");
    assert!(full_word_hits(&fx).await);
    assert!(partial_is_rejected(&fx).await);
    let metrics = fx.admin("/metrics").await.1;
    let rebuilds_before = metric(&metrics, r#"gitfar_search_rebuilds_total{result="ok"}"#);

    // Flip the live option without scheduling yet: the serving directory still lacks `tri`, so
    // full internal words keep working through the word prefilter and partials stay rejected.
    rewrite_trigram_option(&fx, true);
    let pending = status(&fx).await;
    assert!(
        pending["rules"].as_str().unwrap().contains("tri"),
        "{pending}"
    );
    assert_eq!(pending["generation"], generation_off, "{pending}");
    assert!(full_word_hits(&fx).await);
    assert!(partial_is_rejected(&fx).await);

    // The scheduled reconcile builds a new generation side by side and switches only after it is
    // ready; the old directory remains available for rollback.
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let enabled = status(&fx).await;
    assert_eq!(enabled["state"], "ready", "{enabled}");
    assert!(
        enabled["rules"].as_str().unwrap().contains("tri"),
        "{enabled}"
    );
    let generation_on = enabled["generation"].as_str().unwrap().to_owned();
    assert_ne!(generation_on, generation_off, "{enabled}");
    assert_eq!(enabled["rollback_available"], true, "{enabled}");
    let metrics = fx.admin("/metrics").await.1;
    assert!(
        metric(&metrics, r#"gitfar_search_rebuilds_total{result="ok"}"#) > rebuilds_before,
        "{metrics}"
    );
    assert!(full_word_hits(&fx).await);
    let partial = fx
        .search_ok(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&partial), ["src/caller.txt"], "{partial}");

    // Disabling in config does not retract capability from the still-serving tri schema.
    rewrite_trigram_option(&fx, false);
    let partial = fx
        .search_ok(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&partial), ["src/caller.txt"], "{partial}");

    // Roll back to the retained no-tri generation and restart while trigrams are disabled. The
    // old directory serves full internal words without assuming a `tri` field exists.
    assert!(
        !fx.cache_dir.join("search.manifest.json").exists(),
        "generations must be derived from the search link and directories"
    );
    assert_eq!(link_generation(&fx.cache_dir), generation_on);
    let generations = complete_generations(&fx.cache_dir);
    assert_eq!(generations.len(), 2, "{generations:?}");
    let previous_generation = generations
        .into_iter()
        .find(|g| g != &generation_on)
        .expect("retained rollback generation");
    assert_eq!(previous_generation, generation_off);
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let link = cache_dir.join("search");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(format!("search.generations/{previous_generation}"), &link)
                .unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;
    fx.cache.refresh(SWITCH_REPO, None).await;
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let rolled = status(&fx).await;
    assert_eq!(rolled["state"], "ready", "{rolled}");
    assert_eq!(rolled["generation"], generation_off, "{rolled}");
    assert!(
        !rolled["rules"].as_str().unwrap().contains("tri"),
        "{rolled}"
    );
    assert_eq!(rolled["rollback_available"], true, "{rolled}");
    assert_eq!(link_generation(&fx.cache_dir), generation_off);
    assert_eq!(
        complete_generations(&fx.cache_dir),
        vec![generation_off.clone(), generation_on.clone()],
        "manual link rollback must retain the original active generation as the new rollback"
    );
    assert!(
        !fx.cache_dir.join("search.manifest.json").exists(),
        "restart recovery must not recreate a manifest"
    );
    assert!(full_word_hits(&fx).await);
    assert!(partial_is_rejected(&fx).await);

    // Toggling the option both ways now uses the same side-by-side path and published generation.
    let mut fx = fx;
    fx.reload(switch_spec(true));
    fx.cache.search_index().wait_idle().await;
    let enabled_again = status(&fx).await;
    assert_eq!(enabled_again["state"], "ready", "{enabled_again}");
    assert_ne!(
        enabled_again["generation"], generation_off,
        "{enabled_again}"
    );
    assert!(
        enabled_again["rules"].as_str().unwrap().contains("tri"),
        "{enabled_again}"
    );
    let partial = fx
        .search_ok(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    assert_eq!(hit_paths(&partial), ["src/caller.txt"], "{partial}");

    fx.reload(switch_spec(false));
    fx.cache.search_index().wait_idle().await;
    let disabled_again = status(&fx).await;
    assert_eq!(disabled_again["state"], "ready", "{disabled_again}");
    assert_ne!(
        disabled_again["generation"], enabled_again["generation"],
        "{disabled_again}"
    );
    assert!(
        !disabled_again["rules"].as_str().unwrap().contains("tri"),
        "{disabled_again}"
    );
    assert!(full_word_hits(&fx).await);
    assert!(partial_is_rejected(&fx).await);
}

const POOL80: &str = "example.com/acme/tri-pool-80";
const POOL81_PASS: &str = "example.com/acme/tri-pool-81-pass";
const POOL81_NONE: &str = "example.com/acme/tri-pool-81-none";
const DENIED: &str = "example.com/acme/tri-denied";

fn trigram_pool_files(distractors: usize, target: bool) -> Vec<(String, Vec<u8>)> {
    // Contains every trigram of `abcdef` without the contiguous literal.
    let mut files: Vec<(String, Vec<u8>)> = (0..distractors)
        .map(|i| (format!("src/d{i:03}.txt"), b"abc bcd cde def\n".to_vec()))
        .collect();
    if target {
        files.push(("src/z_target.txt".into(), b"abcdef\n".to_vec()));
    }
    files
}

fn as_refs(files: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect()
}

#[tokio::test]
async fn trigram_pool_truncates_and_scope_precedes_pool() {
    let f80 = trigram_pool_files(79, true);
    let f81p = trigram_pool_files(80, true);
    let f81n = trigram_pool_files(81, false);
    let denied_files: Vec<(String, Vec<u8>)> = (0..100)
        .map(|i| (format!("src/x{i:03}.txt"), b"abcdef\n".to_vec()))
        .collect();
    let r80 = as_refs(&f80);
    let r81p = as_refs(&f81p);
    let r81n = as_refs(&f81n);
    let rd = as_refs(&denied_files);
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (POOL80, &r80),
        (POOL81_PASS, &r81p),
        (POOL81_NONE, &r81n),
        (DENIED, &rd),
    ];
    let spec = ConfigSpec::new(
        &["example.com/acme"],
        &[POOL80, POOL81_PASS, POOL81_NONE, DENIED],
    )
    .search_repos(Some(&[POOL80, POOL81_PASS, POOL81_NONE, DENIED]))
    .search_extra("trigrams = true")
    .tokens(vec![
        support::TokenSpec::global(),
        support::TokenSpec::new("pool-only", support::SCOPED_TOKEN, Some(&[POOL80])),
    ]);
    let fx = Fixture::new(&repos, spec);
    for repo in [POOL80, POOL81_PASS, POOL81_NONE, DENIED] {
        fx.warm(GOOD_TOKEN, repo).await;
    }

    // Exactly 80 word-filter-passing trigram candidates need no extra-candidate warning.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "abcdef", "mode": "literal", "repos": [POOL80]}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/z_target.txt"], "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");

    // An 81st candidate warns, both when the first 80 still yield a hit and when none verify.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "abcdef", "mode": "literal", "repos": [POOL81_PASS]}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/z_target.txt"], "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["literal_verification_pool_truncated"]),
        "{r}"
    );
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "abcdef", "mode": "literal", "repos": [POOL81_NONE]}),
        )
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["literal_verification_pool_truncated"]),
        "{r}"
    );

    // A scoped caller only sees its authorised repository: denied high-volume candidates are
    // excluded before the 81-result pool and cannot trigger truncation or displace the target.
    let r = fx
        .search_ok(
            support::SCOPED_TOKEN,
            json!({"query": "abcdef", "mode": "literal"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    assert_eq!(hit_paths(&r), ["src/z_target.txt"], "{r}");

    let (code, denied) = fx
        .search(
            support::SCOPED_TOKEN,
            json!({"query": "abcdef", "mode": "literal", "repos": [DENIED]}),
        )
        .await;
    assert_eq!(code, axum::http::StatusCode::NOT_FOUND, "{denied}");
}

const EVAL_REPO: &str = "example.com/acme/trigram-eval";
const EVAL_METHODS: usize = 24;
const EVAL_DISTRACTORS: usize = 120;

#[derive(Debug)]
struct LiteralPhase {
    target_found: usize,
    hits_total: usize,
    verified: f64,
    truncated_requests: usize,
    truncated_metric: f64,
    requests: usize,
    p95_ms: f64,
    exact_first: usize,
}

async fn measure_literal_phase(
    fx: &Fixture,
    queries: &[(String, String)],
    expect_exact_first: bool,
) -> LiteralPhase {
    use std::collections::HashMap;
    use std::time::Instant;

    let (_, before) = fx.admin_nowait("/metrics").await;
    let verified_before = metric(&before, "gitfar_search_literal_verified_total");
    let truncated_before = metric(
        &before,
        "gitfar_search_literal_verification_truncated_total",
    );
    let sha = fx.sha(EVAL_REPO).to_owned();
    let mut lines_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut latencies = Vec::with_capacity(queries.len());
    let mut target_found = 0usize;
    let mut hits_total = 0usize;
    let mut truncated_requests = 0usize;
    let mut exact_first = 0usize;

    for (query, target_path) in queries {
        let started = Instant::now();
        let (code, r) = fx
            .request_nowait(
                "POST",
                "/v2/search_code",
                Some(GOOD_TOKEN),
                Some(json!({
                    "mode": "literal",
                    "query": query,
                    "repos": [EVAL_REPO],
                    "k": 8
                })),
            )
            .await;
        latencies.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(code, axum::http::StatusCode::OK, "{query}: {r}");
        assert_eq!(r["diagnostics"]["route"], "literal", "{query}: {r}");
        if r["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "literal_verification_pool_truncated")
        {
            truncated_requests += 1;
        }
        let hits = r["hits"].as_array().unwrap();
        hits_total += hits.len();
        if hits.iter().any(|h| h["path"] == target_path.as_str()) {
            target_found += 1;
        }
        if expect_exact_first {
            assert_eq!(
                hits.first().map(|h| h["path"].as_str().unwrap()),
                Some(target_path.as_str()),
                "boundary boost must rank the exact definition first: {query}: {r}"
            );
            exact_first += 1;
        }
        for hit in hits {
            let path = hit["path"].as_str().unwrap();
            let snippet = hit["snippet"].as_str().unwrap();
            assert_eq!(hit["repo"], EVAL_REPO, "{query}: {hit}");
            assert_eq!(hit["resolved_commit"], sha, "{query}: {hit}");
            assert!(
                snippet.contains(query.as_str()),
                "every literal hit must contain the raw query {query:?}: {hit}"
            );
            let lines = lines_cache
                .entry(path.to_owned())
                .or_insert_with(|| fx.upstream_lines(EVAL_REPO, &sha, path));
            let start = hit["start_line"].as_u64().unwrap() as usize;
            let end = hit["end_line"].as_u64().unwrap() as usize;
            let expected: String = lines[start - 1..end].concat();
            assert_eq!(
                snippet, expected,
                "displayed snippet must match git {sha}:{path} lines {start}..{end}"
            );
        }
    }

    let (_, after) = fx.admin_nowait("/metrics").await;
    let verified = metric(&after, "gitfar_search_literal_verified_total") - verified_before;
    let truncated_metric =
        metric(&after, "gitfar_search_literal_verification_truncated_total") - truncated_before;
    latencies.sort_by(f64::total_cmp);
    let index = ((latencies.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(latencies.len().saturating_sub(1));
    let p95_ms = latencies.get(index).copied().unwrap_or(0.0);
    LiteralPhase {
        target_found,
        hits_total,
        verified,
        truncated_requests,
        truncated_metric,
        requests: queries.len(),
        p95_ms,
        exact_first,
    }
}

async fn other_mode_results(fx: &Fixture) -> Vec<Value> {
    let mut out = Vec::new();
    for (mode, query) in [
        ("token", "method_03_run"),
        ("definition", "method_03_run"),
        ("words", "method_03_run"),
        ("auto", "method_03_run"),
    ] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"mode": mode, "query": query, "repos": [EVAL_REPO], "k": 8}),
            )
            .await;
        assert!(
            !r["hits"].as_array().unwrap().is_empty(),
            "{mode} fixture must yield hits: {r}"
        );
        out.push(json!({
            "route": r["diagnostics"]["route"],
            "diagnostics": r["diagnostics"],
            "hits": r["hits"],
        }));
    }
    out
}

#[tokio::test]
#[ignore = "two-build comparison; run in release with --ignored --nocapture --test-threads=1"]
async fn release_comparison_two_builds_verbatim() {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..EVAL_METHODS {
        files.push((
            format!("src/zz/target_{i:02}.rs"),
            format!(
                "pub fn method_{i:02}_run(&self, value: u32) -> u32 {{\n    self.value()\n}}\n"
            )
            .into_bytes(),
        ));
        files.push((
            format!("src/aa_prefixed/pre_{i:02}.rs"),
            format!(
                "pub fn my_method_{i:02}_run(&self, value: u32) -> u32 {{\n    self.value()\n}}\n"
            )
            .into_bytes(),
        ));
    }
    for i in 0..EVAL_DISTRACTORS {
        files.push((
            format!("src/aa_distract/d_{i:03}.rs"),
            format!("pub fn other_{i:03}(&self, value: u32) -> u32 {{\n    self.value()\n}}\n")
                .into_bytes(),
        ));
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> = vec![(EVAL_REPO, &refs)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[EVAL_REPO])
        .search_repos(Some(&[EVAL_REPO]))
        .search_extra("trigrams = false");
    let mut fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, EVAL_REPO).await;

    let full_queries: Vec<(String, String)> = (0..EVAL_METHODS)
        .map(|i| {
            (
                format!("method_{i:02}_run(&self,"),
                format!("src/zz/target_{i:02}.rs"),
            )
        })
        .collect();
    let truncated_queries: Vec<(String, String)> = (0..EVAL_METHODS)
        .map(|i| {
            (
                format!("ethod_{i:02}_run(&self,"),
                format!("src/zz/target_{i:02}.rs"),
            )
        })
        .collect();

    let off_status = status(&fx).await;
    let off_bytes = off_status["index_bytes"]["active"].as_u64().unwrap();

    // Baseline build: word prefilter plus optional boundary-word boost.
    let off_full = measure_literal_phase(&fx, &full_queries, true).await;
    let off_trunc = measure_literal_phase(&fx, &truncated_queries, false).await;
    let off_other = other_mode_results(&fx).await;
    println!("build=off active_bytes={off_bytes}");
    println!(
        "strategy=regular_word_prefilter query=truncated target_found={} hits={} verified={} trunc_requests={} trunc_metric={} trunc_rate={:.3} p95_ms={:.3}",
        off_trunc.target_found,
        off_trunc.hits_total,
        off_trunc.verified,
        off_trunc.truncated_requests,
        off_trunc.truncated_metric,
        off_trunc.truncated_requests as f64 / off_trunc.requests as f64,
        off_trunc.p95_ms,
    );
    println!(
        "strategy=boundary_word_boost query=full target_found={} hits={} verified={} trunc_requests={} trunc_metric={} trunc_rate={:.3} p95_ms={:.3} exact_first={}",
        off_full.target_found,
        off_full.hits_total,
        off_full.verified,
        off_full.truncated_requests,
        off_full.truncated_metric,
        off_full.truncated_requests as f64 / off_full.requests as f64,
        off_full.p95_ms,
        off_full.exact_first,
    );

    // Second build over the same repos and commits: enable trigrams, which triggers the
    // side-by-side rebuild into an independent generation directory.
    fx.reload(
        ConfigSpec::new(&["example.com/acme"], &[EVAL_REPO])
            .search_repos(Some(&[EVAL_REPO]))
            .search_extra("trigrams = true"),
    );
    fx.cache.search_index().wait_idle().await;
    let on_status = status(&fx).await;
    assert_eq!(on_status["state"], "ready", "{on_status}");
    assert_eq!(on_status["rollback_available"], true, "{on_status}");
    assert_ne!(
        on_status["generation"], off_status["generation"],
        "{on_status}"
    );
    let on_bytes = on_status["index_bytes"]["active"].as_u64().unwrap();

    let on_full = measure_literal_phase(&fx, &full_queries, true).await;
    let on_trunc = measure_literal_phase(&fx, &truncated_queries, false).await;
    let on_other = other_mode_results(&fx).await;
    println!("build=tri active_bytes={on_bytes}");
    println!(
        "strategy=trigrams query=full target_found={} hits={} verified={} trunc_requests={} trunc_metric={} trunc_rate={:.3} p95_ms={:.3} exact_first={}",
        on_full.target_found,
        on_full.hits_total,
        on_full.verified,
        on_full.truncated_requests,
        on_full.truncated_metric,
        on_full.truncated_requests as f64 / on_full.requests as f64,
        on_full.p95_ms,
        on_full.exact_first,
    );
    println!(
        "strategy=trigrams query=truncated target_found={} hits={} verified={} trunc_requests={} trunc_metric={} trunc_rate={:.3} p95_ms={:.3}",
        on_trunc.target_found,
        on_trunc.hits_total,
        on_trunc.verified,
        on_trunc.truncated_requests,
        on_trunc.truncated_metric,
        on_trunc.truncated_requests as f64 / on_trunc.requests as f64,
        on_trunc.p95_ms,
    );

    // Complete method signatures are found by both builds with the exact definition ranked first
    // by the boundary boost; truncated signatures need the trigram candidate set.
    assert_eq!(off_full.target_found, EVAL_METHODS);
    assert_eq!(on_full.target_found, EVAL_METHODS);
    assert_eq!(off_full.exact_first, EVAL_METHODS);
    assert_eq!(on_full.exact_first, EVAL_METHODS);
    assert_eq!(on_trunc.target_found, EVAL_METHODS);
    assert!(
        off_trunc.target_found < on_trunc.target_found,
        "trigram prefilter must improve truncated-signature recall: off={off_trunc:?} on={on_trunc:?}"
    );
    assert!(
        on_bytes > off_bytes,
        "tri build must add index bytes: off={off_bytes} on={on_bytes}"
    );

    // Other modes keep identical matching and ranking semantics across both schemas.
    assert_eq!(off_other, on_other);
}
