//! Explicit `literal` search over HTTP `search_code`: bounded-word prefilter, verbatim
//! verification, candidate-pool truncation and actionable errors.

mod support;

use std::collections::BTreeSet;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const REPO: &str = "example.com/acme/literal-boundary";

fn boundary_fixture() -> Fixture {
    let mut files: Vec<(String, Vec<u8>)> = (0..90)
        .map(|i| (format!("distract/d{i:02}.txt"), b"refund\n".to_vec()))
        .collect();
    files.push((
        "src/caller.txt".into(),
        b"fn call() {\n    client.refund(amount);\n}\n".to_vec(),
    ));
    files.push((
        "src/scattered.txt".into(),
        b"let client = 1;\nlet refund = 2;\n".to_vec(),
    ));
    // Path order puts the prefixed file first, so only the boundary boost can rank the exact
    // name ahead of it when required-term scores tie.
    files.push((
        "src/a_prefixed.txt".into(),
        b"fn my_follow_head(&self, x: u32) {}\n".to_vec(),
    ));
    files.push((
        "src/z_exact.txt".into(),
        b"fn follow_head(&self, x: u32) {}\n".to_vec(),
    ));
    files.push(("src/self_only.txt".into(), b"self.value();\n".to_vec()));

    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &refs)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO]).search_repos(Some(&[REPO]));
    Fixture::new(&repos, spec)
}

fn hit_paths(r: &Value) -> Vec<&str> {
    r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect()
}

fn hit_set(r: &Value) -> BTreeSet<&str> {
    hit_paths(r).into_iter().collect()
}

#[tokio::test]
async fn boundary_identifier_is_optional() {
    let fx = boundary_fixture();
    fx.warm(GOOD_TOKEN, REPO).await;

    // `client.refund(` requires only the internal full word `refund`; `client` is an optional
    // boost that lifts the complete name over high-frequency refund-only distractors.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal"}),
        )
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

    // `follow_head(&self,` requires only the internal word `self`; a prefixed identifier also
    // passes verbatim verification, while the optional left name boosts the exact name first.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "follow_head(&self,", "mode": "literal"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["route"], "literal", "{r}");
    assert_eq!(
        hit_paths(&r),
        ["src/z_exact.txt", "src/a_prefixed.txt"],
        "{r}"
    );
    assert!(
        r["hits"][1]["snippet"]
            .as_str()
            .unwrap()
            .contains("my_follow_head(&self,"),
        "{r}"
    );
}

const VERBATIM_REPO: &str = "example.com/acme/literal-verbatim";

fn verbatim_fixture() -> Fixture {
    let files: Vec<(&str, &[u8])> = vec![
        ("src/exact_punct.txt", b"let x = client.refund(amount);\n"),
        ("src/wrong_case.txt", b"let x = Client.Refund(amount);\n"),
        ("src/scattered.txt", b"let client=1;let refund=2;\n"),
        ("src/spaced_punct.txt", b"let x = client .refund(amount);\n"),
        ("src/quote_exact.txt", b"let msg = \"refund failed\";\n"),
        ("src/quote_case.txt", b"let msg = \"Refund failed\";\n"),
        ("src/quote_missing.txt", b"let msg = refund-failed;\n"),
        ("src/quote_space.txt", b"let msg = \"refund  failed\";\n"),
        ("src/paren_exact.txt", b"foo(bar);\n"),
        ("src/paren_spaced.txt", b"foo( bar );\n"),
        ("src/ws_exact.txt", b"let x = refund = 1;\n"),
        ("src/ws_tight.txt", b"let x = refund(1);\n"),
        ("src/trim_exact.txt", b"call( client.refund( a );"),
        ("src/trim_tight.txt", b"call(client.refund(a);"),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(VERBATIM_REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[VERBATIM_REPO])
        .search_repos(Some(&[VERBATIM_REPO]));
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn literal_preserves_case_space_and_punctuation() {
    let fx = verbatim_fixture();
    fx.warm(GOOD_TOKEN, VERBATIM_REPO).await;

    // Case, inner/outer spaces, quotes, dots and parentheses must match the raw query exactly.
    for (query, expected) in [
        (
            "client.refund(",
            &[
                "src/exact_punct.txt",
                "src/trim_exact.txt",
                "src/trim_tight.txt",
            ][..],
        ),
        ("\"refund failed\"", &["src/quote_exact.txt"][..]),
        ("foo(bar)", &["src/paren_exact.txt"][..]),
        (" refund ", &["src/ws_exact.txt"][..]),
        (" client.refund( ", &["src/trim_exact.txt"][..]),
    ] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "literal"}))
            .await;
        assert_eq!(r["diagnostics"]["route"], "literal", "{query}: {r}");
        let expected: BTreeSet<&str> = expected.iter().copied().collect();
        assert_eq!(hit_set(&r), expected, "{query}: {r}");
        for hit in r["hits"].as_array().unwrap() {
            let snippet = hit["snippet"].as_str().unwrap();
            assert!(
                snippet.contains(query),
                "{query}: displayed snippet lacks full verbatim hit: {hit}"
            );
        }
    }
}

const POOL80: &str = "example.com/acme/literal-pool-80";
const POOL81_PASS: &str = "example.com/acme/literal-pool-81-pass";
const POOL81_NONE: &str = "example.com/acme/literal-pool-81-none";

fn pool_files(distractors: usize, target: bool) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = (0..distractors)
        .map(|i| (format!("src/d{i:03}.txt"), b"refund\n".to_vec()))
        .collect();
    if target {
        files.push(("src/z_target.txt".into(), b"client.refund(1);\n".to_vec()));
    }
    files
}

#[tokio::test]
async fn pool_warning_requires_an_extra_candidate() {
    let f80 = pool_files(79, true);
    let f81p = pool_files(80, true);
    let f81n = pool_files(81, false);
    let r80: Vec<(&str, &[u8])> = f80
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let r81p: Vec<(&str, &[u8])> = f81p
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let r81n: Vec<(&str, &[u8])> = f81n
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(POOL80, &r80), (POOL81_PASS, &r81p), (POOL81_NONE, &r81n)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[POOL80, POOL81_PASS, POOL81_NONE])
        .search_repos(Some(&[POOL80, POOL81_PASS, POOL81_NONE]));
    let fx = Fixture::new(&repos, spec);
    for repo in [POOL80, POOL81_PASS, POOL81_NONE] {
        fx.warm(GOOD_TOKEN, repo).await;
    }

    // Exactly 80 candidates need no extra-candidate warning.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal", "repos": [POOL80]}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/z_target.txt"], "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");

    // An 81st candidate triggers truncation even when the first 80 still yield a hit.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal", "repos": [POOL81_PASS]}),
        )
        .await;
    assert_eq!(hit_paths(&r), ["src/z_target.txt"], "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["literal_verification_pool_truncated"]),
        "{r}"
    );

    // Even when none of the first 80 candidates verifies, the warning reports that a complete
    // zero result was not proven.
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal", "repos": [POOL81_NONE]}),
        )
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["literal_verification_pool_truncated"]),
        "{r}"
    );
}

const ERROR_REPO: &str = "example.com/acme/literal-errors";

#[tokio::test]
async fn no_safe_term_is_not_a_miss() {
    let files: Vec<(&str, &[u8])> = vec![
        ("src/caller.txt", b"client.refund(1);\n"),
        ("src/word.txt", b"let id = 1;\n"),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(ERROR_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ERROR_REPO]).search_repos(Some(&[ERROR_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ERROR_REPO).await;

    // No full word is bounded inside `lient.re`: tell the caller trigrams or fixed-string grep.
    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "lient.re", "mode": "literal"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{r}");
    assert_eq!(r["error"]["code"], "invalid_argument", "{r}");
    let message = r["error"]["message"].as_str().unwrap().to_lowercase();
    assert!(message.contains("trigram"), "{r}");
    assert!(message.contains("grep -f"), "{r}");
    assert!(message.contains("single-repo"), "{r}");

    // A complete short word stays an explicit error suggesting `token`; it never auto-switches.
    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "id", "mode": "literal"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{r}");
    assert_eq!(r["error"]["code"], "invalid_argument", "{r}");
    let message = r["error"]["message"].as_str().unwrap().to_lowercase();
    assert!(message.contains("token"), "{r}");

    // The suggestion is actionable and unchanged: token mode finds the complete word.
    let token = fx
        .search_ok(GOOD_TOKEN, json!({"query": "id", "mode": "token"}))
        .await;
    assert_eq!(token["diagnostics"]["route"], "token", "{token}");
    assert_eq!(hit_paths(&token), ["src/word.txt"], "{token}");
}

const SCAN_REPO: &str = "example.com/acme/literal-scan";

#[tokio::test]
async fn literal_matches_direct_commit_scan_with_known_boundaries() {
    let mut split = String::new();
    for i in 1..=79 {
        split.push_str(&format!("let filler_{i:02} = {i};\n"));
    }
    split.push_str("let x = client.\n");
    split.push_str("refund(amount);\n");
    let long = format!("client.refund( {};\n", "x".repeat(3200));
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/ok.txt",
            b"let a = 1;\nlet x = client.refund(amount);\nlet z = 2;\n",
        ),
        ("src/split.txt", split.as_bytes()),
        ("src/binary.bin", b"client.refund(1);\0\n"),
        ("src/non_utf8.txt", b"client.refund(1); \xff\n"),
        ("src/long.txt", long.as_bytes()),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(SCAN_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[SCAN_REPO]).search_repos(Some(&[SCAN_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, SCAN_REPO).await;

    let sha = fx.sha(SCAN_REPO).to_owned();
    let upstream = fx.upstream(SCAN_REPO);
    let show = |path: &str| support::git(&upstream, &["show", &format!("{sha}:{path}")]);
    let known = [
        "src/ok.txt",
        "src/split.txt",
        "src/binary.bin",
        "src/non_utf8.txt",
        "src/long.txt",
    ];

    // Direct raw-byte scan of the same commit finds the query in the indexed file and in
    // excluded files; literal only returns indexed, single-segment matches.
    let direct: BTreeSet<&str> = known
        .iter()
        .copied()
        .filter(|p| show(p).contains("client.refund("))
        .collect();
    assert_eq!(
        direct,
        BTreeSet::from([
            "src/ok.txt",
            "src/binary.bin",
            "src/non_utf8.txt",
            "src/long.txt"
        ]),
        "fixture sanity"
    );
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "client.refund(", "mode": "literal"}),
        )
        .await;
    assert_eq!(hit_set(&r), BTreeSet::from(["src/ok.txt"]), "{r}");
    let hit = &r["hits"][0];
    assert_eq!(hit["resolved_commit"], sha, "{hit}");
    assert_eq!(hit["start_line"], 1, "{hit}");
    assert_eq!(hit["end_line"], 3, "{hit}");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(snippet.contains("client.refund("), "{hit}");
    let expected: String = fx.upstream_lines(SCAN_REPO, &sha, "src/ok.txt").concat();
    assert_eq!(snippet, expected, "{hit}");
    let (status, read) = fx
        .read(GOOD_TOKEN, SCAN_REPO, &sha, "src/ok.txt", Some(1), Some(3))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read["text"]
            .as_str()
            .unwrap()
            .split_inclusive('\n')
            .map(|l| l.split_once('\t').unwrap().1)
            .collect::<String>(),
        expected,
        "{read}"
    );

    // The raw commit contains `client.\nrefund(` across the 80-line segment boundary, but no
    // single displayed segment does; cross-segment matches are not guaranteed.
    let split_query = "client.\nrefund(";
    let direct: Vec<&str> = known
        .iter()
        .copied()
        .filter(|p| show(p).contains(split_query))
        .collect();
    assert_eq!(direct, ["src/split.txt"], "fixture sanity");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": split_query, "mode": "literal"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
}
