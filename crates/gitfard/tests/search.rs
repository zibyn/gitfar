//! `POST /v2/search_code` end to end against warmed local bare upstreams, with `POST /v1/read`
//! checking every hit back against the source at its own resolved commit.

mod support;

use std::collections::BTreeSet;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";
const BETA: &str = "example.com/acme/beta";

fn token_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[
        (
            ALPHA,
            &[
                (
                    "src/comment.rs",
                    b"// E_0042_00_07 marks retryable failures\n",
                ),
                ("src/const.rs", b"const OUTSIDE: &str = \"E_0042_00_07\";\n"),
                ("src/def.rs", b"fn E_0042_00_07() {}\n"),
                (
                    "src/string.rs",
                    b"fn call() { println!(\"E_0042_00_07\"); }\n",
                ),
                (
                    "src/dup.rs",
                    b"const A: &str = \"E_0042_00_07\";\n\
                      const B: &str = \"e_0042_00_07\";\n\
                      const C: &str = \"E_0042_00_07\";\n",
                ),
                (
                    "src/other.rs",
                    b"fn prefix_E_0042_00_07() {}\nfn E_0042_00_07_extra() {}\n",
                ),
            ],
        ),
        (
            BETA,
            &[
                (
                    "src/lib.rs",
                    b"// beta copy E_0042_00_07\n\
                      pub fn retry() { let code = \"E_0042_00_07\"; }\n",
                ),
                (
                    "src/other.rs",
                    b"const LONG: &str = \"E_0042_00_07_EXTRA\";\n",
                ),
            ],
        ),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    Fixture::new(repos, spec)
}

fn read_text_lines(read: &Value) -> Vec<String> {
    read["text"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(|l| l.split_once('\t').unwrap().1.to_owned())
        .collect()
}

#[tokio::test]
async fn token_hit_reads_back_at_its_own_commit() {
    let fx = token_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "E_0042_00_07"}))
        .await;
    assert_eq!(r["diagnostics"]["route"], "token", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");

    let hits = r["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        6,
        "def/comment/string/const/duplicate + beta; longer identifiers must not match: {r}"
    );
    let repos: BTreeSet<&str> = hits.iter().map(|h| h["repo"].as_str().unwrap()).collect();
    assert_eq!(repos, BTreeSet::from([ALPHA, BETA]));
    let coords: BTreeSet<(&str, &str)> = hits
        .iter()
        .map(|h| (h["repo"].as_str().unwrap(), h["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        coords,
        BTreeSet::from([
            (ALPHA, "src/comment.rs"),
            (ALPHA, "src/const.rs"),
            (ALPHA, "src/def.rs"),
            (ALPHA, "src/string.rs"),
            (ALPHA, "src/dup.rs"),
            (BETA, "src/lib.rs"),
        ]),
        "same word in src/dup.rs returns once: {r}"
    );
    let mut seen = BTreeSet::new();
    for hit in hits {
        let repo = hit["repo"].as_str().unwrap();
        let sha = hit["resolved_commit"].as_str().unwrap();
        assert_eq!(sha, fx.sha(repo), "{hit}");
        assert_eq!(sha.len(), 40, "{hit}");
        let path = hit["path"].as_str().unwrap();
        assert_eq!(hit["lang"], "rust", "{hit}");
        assert!(
            hit.get("symbol").is_some(),
            "symbol is present and nullable: {hit}"
        );
        assert!(hit["symbol"].is_null(), "{hit}");
        let start = hit["start_line"].as_u64().unwrap() as usize;
        let end = hit["end_line"].as_u64().unwrap() as usize;
        assert_eq!(start, 1, "{hit}");
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(snippet.to_lowercase().contains("e_0042_00_07"), "{hit}");
        assert!(seen.insert((repo.to_owned(), path.to_owned(), start)));

        // The source at this exact commit, not another repo's copy or a later commit.
        let original = fx.upstream_lines(repo, sha, path);
        let expected: Vec<String> = original[start - 1..end].to_vec();
        let snippet_lines: Vec<String> = snippet.split_inclusive('\n').map(str::to_owned).collect();
        assert_eq!(snippet_lines, expected, "{hit}");

        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                repo,
                sha,
                path,
                Some(start as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read["resolved_commit"], sha);
        assert_eq!(read_text_lines(&read), expected, "{hit}");
    }

    // Case folding preserves underscores and digits; same word in one segment returns once.
    let lower = fx
        .search_ok(GOOD_TOKEN, json!({"query": "e_0042_00_07"}))
        .await;
    let lower_hits = lower["hits"].as_array().unwrap();
    assert_eq!(lower_hits.len(), 6, "{lower}");
    let lower_repos: BTreeSet<&str> = lower_hits
        .iter()
        .map(|h| h["repo"].as_str().unwrap())
        .collect();
    assert_eq!(lower_repos, repos);

    // A substring of a longer identifier is not a full word in token mode.
    let partial = fx
        .search_ok(GOOD_TOKEN, json!({"query": "0042_00_07", "mode": "token"}))
        .await;
    assert_eq!(partial["hits"], json!([]), "{partial}");
}

const VISIBLE: &str = "example.com/acme/visible";
const HIDDEN: &str = "example.com/acme/hidden";
const UNLISTED: &str = "example.com/acme/unlisted";
const VISIBLE_TOKEN: &str = "gfr_visible";
const EMPTY_TOKEN: &str = "gfr_empty";

fn pool_fixture() -> Fixture {
    let mut visible = String::from("// needle\n");
    for i in 0..79 {
        visible.push_str(&format!("let filler_{i} = {i};\n"));
    }
    let visible_data = visible.into_bytes();
    let visible_files: Vec<(&str, &[u8])> = vec![("target.rs", visible_data.as_slice())];

    let hidden_data: Vec<(String, Vec<u8>)> = (0..90)
        .map(|i| (format!("f{i:02}.rs"), b"needle\n".to_vec()))
        .collect();
    let hidden_refs: Vec<(String, Vec<u8>)> = hidden_data;
    let hidden_files: Vec<(&str, &[u8])> = hidden_refs
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();

    let unlisted_files: Vec<(&str, &[u8])> = vec![("u.rs", b"needle\n")];

    let repos: Vec<support::RepoSpec<'_>> = vec![
        (VISIBLE, &visible_files),
        (HIDDEN, &hidden_files),
        (UNLISTED, &unlisted_files),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[VISIBLE, HIDDEN, UNLISTED])
        .search_repos(Some(&[VISIBLE, HIDDEN]))
        .tokens(vec![
            support::TokenSpec::global(),
            support::TokenSpec::new("visible-only", VISIBLE_TOKEN, Some(&[VISIBLE])),
            support::TokenSpec::new("no-targets", EMPTY_TOKEN, Some(&["example.com/other"])),
        ]);
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn hidden_hits_do_not_consume_the_pool() {
    let fx = pool_fixture();
    fx.warm(GOOD_TOKEN, VISIBLE).await;
    fx.warm(GOOD_TOKEN, HIDDEN).await;
    fx.warm(GOOD_TOKEN, UNLISTED).await;

    // Sanity: the hidden repo is searchable and its >80 short, high-scoring segments fill the
    // candidate pool when no token scope narrows the corpus.
    let all = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "needle", "mode": "token", "k": 80}),
        )
        .await;
    let all_hits = all["hits"].as_array().unwrap();
    assert_eq!(all_hits.len(), 80, "{all}");
    assert!(all_hits.iter().all(|h| h["repo"] == HIDDEN), "{all}");

    // Default k is 8; an explicit repo filter is also applied before the pool is cut.
    let default = fx
        .search_ok(GOOD_TOKEN, json!({"query": "needle", "mode": "token"}))
        .await;
    assert_eq!(default["hits"].as_array().unwrap().len(), 8, "{default}");
    let explicit = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "needle", "mode": "token", "repos": [VISIBLE]}),
        )
        .await;
    assert_eq!(explicit["hits"].as_array().unwrap().len(), 1, "{explicit}");
    assert_eq!(explicit["hits"][0]["repo"], VISIBLE, "{explicit}");

    // The scoped token must not see hidden documents, and they must not consume its pool.
    let r = fx
        .search_ok(VISIBLE_TOKEN, json!({"query": "needle", "mode": "token"}))
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["repo"], VISIBLE, "{r}");
    assert_eq!(hits[0]["path"], "target.rs", "{r}");
    let shown = r.to_string();
    assert!(
        !shown.contains(HIDDEN),
        "diagnostics/hits leaked hidden repo: {shown}"
    );

    // An empty authorized target set stays empty instead of widening to the global index.
    let none = fx
        .search_ok(EMPTY_TOKEN, json!({"query": "needle", "mode": "token"}))
        .await;
    assert_eq!(none["hits"], json!([]), "{none}");
    assert_eq!(none["diagnostics"]["coverage"], "ready", "{none}");
    let none_shown = none.to_string();
    assert!(!none_shown.contains(HIDDEN), "{none_shown}");
    assert!(!none_shown.contains(VISIBLE), "{none_shown}");

    // Explicit unauthorized, unlisted and nonexistent repos all get the same not_found body.
    let (status_hidden, denied) = fx
        .search(
            VISIBLE_TOKEN,
            json!({"query": "needle", "mode": "token", "repos": [HIDDEN]}),
        )
        .await;
    assert_eq!(status_hidden, axum::http::StatusCode::NOT_FOUND, "{denied}");
    assert_eq!(denied["error"]["code"], "not_found", "{denied}");
    let (status_missing, missing) = fx
        .search(
            VISIBLE_TOKEN,
            json!({
                "query": "needle",
                "mode": "token",
                "repos": ["example.com/acme/missing"]
            }),
        )
        .await;
    assert_eq!(status_missing, status_hidden);
    assert_eq!(
        missing, denied,
        "unauthorized and missing must be indistinguishable"
    );
    assert!(!denied.to_string().contains(HIDDEN), "{denied}");
    let (status_unlisted, unlisted) = fx
        .search(
            GOOD_TOKEN,
            json!({"query": "needle", "mode": "token", "repos": [UNLISTED]}),
        )
        .await;
    assert_eq!(
        status_unlisted,
        axum::http::StatusCode::NOT_FOUND,
        "{unlisted}"
    );
    assert_eq!(unlisted, denied);
}

#[tokio::test]
async fn disabled_search_starts_old_config_and_returns_404() {
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"fn marker() { E_0042_00_07(); }\n")],
    )];
    // No [search] table at all: the old configuration still starts and serves single-repo reads.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]);
    let fx = Fixture::new(repos, spec);
    assert!(!fx.cache_dir.join("search").exists());
    fx.warm(GOOD_TOKEN, ALPHA).await;
    assert!(
        !fx.cache_dir.join("search").exists(),
        "warming must not create an index writer"
    );

    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "E_0042_00_07"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{r}");
    let (status, _) = fx
        .request(
            "POST",
            "/v2/search_code",
            None,
            Some(json!({"query": "E_0042_00_07"})),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);

    // An explicitly empty [search].repos is still disabled.
    let mut fx = fx;
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[]));
    fx.reload(spec);
    let (status, r) = fx
        .search(GOOD_TOKEN, json!({"query": "E_0042_00_07"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{r}");
    assert!(!fx.cache_dir.join("search").exists());
}

const GAMMA: &str = "example.com/acme/gamma";

#[tokio::test]
async fn only_warm_and_authorized_intersection_is_indexed() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("same.rs", b"INTERSECT_WORD alpha\n")]),
        (BETA, &[("same.rs", b"INTERSECT_WORD beta\n")]),
        (GAMMA, &[("same.rs", b"INTERSECT_WORD gamma\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, GAMMA])
        .search_repos(Some(&[ALPHA, BETA, GAMMA]));
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    fx.warm(GOOD_TOKEN, GAMMA).await;

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "INTERSECT_WORD"}))
        .await;
    let repos_seen: BTreeSet<&str> = r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["repo"].as_str().unwrap())
        .collect();
    assert_eq!(
        repos_seen,
        BTreeSet::from([ALPHA, GAMMA]),
        "beta is not warmed: {r}"
    );
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");

    // The index lives under the persistent cache, separate from repos/ and tmp/.
    assert!(fx.cache_dir.join("search").join("meta.json").exists());
    assert!(!fx.cache_dir.join("repos").join("search").exists());
    assert!(!fx.cache_dir.join("tmp").join("search").exists());

    // Denying an entry removes it immediately, without touching the single-repo paths.
    let mut denied =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, GAMMA]).search_repos(Some(&[ALPHA, GAMMA]));
    denied.denylist = vec![GAMMA.to_string()];
    fx.reload(denied);
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "INTERSECT_WORD"}))
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["repo"], ALPHA, "{r}");
}

#[tokio::test]
async fn hot_reload_hides_removed_and_indexes_newly_warmed_repos() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/lib.rs", b"HOT_WORD alpha\n")]),
        (BETA, &[("src/lib.rs", b"HOT_WORD beta\n")]),
        (GAMMA, &[("src/lib.rs", b"HOT_WORD gamma\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA]));
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    let repos_of = |r: &Value| -> BTreeSet<String> {
        r["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["repo"].as_str().unwrap().to_owned())
            .collect()
    };

    let r = fx.search_ok(GOOD_TOKEN, json!({"query": "HOT_WORD"})).await;
    assert_eq!(repos_of(&r), BTreeSet::from([ALPHA.to_owned()]), "{r}");

    // Removing alpha from the list hides it immediately; beta is indexed on demand locally.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[BETA]));
    fx.reload(spec);
    let r = fx.search_ok(GOOD_TOKEN, json!({"query": "HOT_WORD"})).await;
    assert_eq!(repos_of(&r), BTreeSet::from([BETA.to_owned()]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");

    // Adding gamma before it is warmed reports partial; after warming it enters search.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA, GAMMA])
        .search_repos(Some(&[BETA, GAMMA]));
    fx.reload(spec);
    let r = fx.search_ok(GOOD_TOKEN, json!({"query": "HOT_WORD"})).await;
    assert_eq!(repos_of(&r), BTreeSet::from([BETA.to_owned()]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "partial", "{r}");

    fx.warm(GOOD_TOKEN, GAMMA).await;
    let r = fx.search_ok(GOOD_TOKEN, json!({"query": "HOT_WORD"})).await;
    assert_eq!(
        repos_of(&r),
        BTreeSet::from([BETA.to_owned(), GAMMA.to_owned()]),
        "{r}"
    );
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");

    // Disabling search again hides the route.
    let mut fx = fx;
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA, GAMMA]);
    fx.reload(spec);
    let (status, r) = fx.search(GOOD_TOKEN, json!({"query": "HOT_WORD"})).await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{r}");
}

#[tokio::test]
async fn query_does_not_touch_the_network() {
    let wrapper_dir = tempfile::tempdir().unwrap();
    let log = wrapper_dir.path().join("git.log");
    let wrapper = wrapper_dir.path().join("logged-git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexec git \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    let o = std::process::Command::new("chmod")
        .arg("+x")
        .arg(&wrapper)
        .status()
        .unwrap();
    assert!(o.success());

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"fn old() { /* NETWORK_WORD */ }\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new_with_git(repos, spec, &wrapper);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let old_sha = fx.sha(ALPHA).to_owned();

    // The upstream default branch moves; only a query is issued, with no refresh/read before it.
    let new_sha = fx.commit_push(
        ALPHA,
        &[("src/lib.rs", Some(b"fn new() {}\n"))],
        "move default branch",
    );
    assert_ne!(new_sha, old_sha);
    std::fs::write(&log, "").unwrap();

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "NETWORK_WORD"}))
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(
        hits[0]["resolved_commit"], old_sha,
        "must keep the indexed commit: {r}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "",
        "search must not invoke git/network commands"
    );

    // Read-back at the old commit still succeeds.
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &old_sha, "src/lib.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
}

#[tokio::test]
async fn refreshed_repo_replaces_whole_repo_and_marker() {
    let repos: support::Repos<'_> = &[(ALPHA, &[("old.rs", b"fn old() { OLD_WORD(); }\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();
    let r = fx.search_ok(GOOD_TOKEN, json!({"query": "OLD_WORD"})).await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], first);

    // New commit deletes old.rs and adds new.rs.
    let second = fx.commit_push(
        ALPHA,
        &[
            ("old.rs", None),
            ("new.rs", Some(b"fn new() { NEW_WORD(); }\n")),
        ],
        "replace file",
    );
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    let old = fx.search_ok(GOOD_TOKEN, json!({"query": "OLD_WORD"})).await;
    assert_eq!(old["hits"], json!([]), "removed file must disappear: {old}");
    assert_eq!(old["diagnostics"]["coverage"], "ready", "{old}");
    let new = fx.search_ok(GOOD_TOKEN, json!({"query": "NEW_WORD"})).await;
    let hits = new["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{new}");
    assert_eq!(hits[0]["path"], "new.rs", "{new}");
    assert_eq!(hits[0]["resolved_commit"], second, "{new}");
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &second, "new.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(read["resolved_commit"], second);

    // An empty tree still advances the repo marker and retires every old hit.
    let empty = fx.commit_push(ALPHA, &[("new.rs", None)], "empty tree");
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");
    let none = fx.search_ok(GOOD_TOKEN, json!({"query": "NEW_WORD"})).await;
    assert_eq!(none["hits"], json!([]), "{none}");
    assert_eq!(none["diagnostics"]["coverage"], "ready", "{none}");
    // The commit is reachable and the repo is still healthy at the new marker.
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &empty, "new.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{read}");
}

#[tokio::test]
async fn index_respects_text_exclusions_line_splitting_and_budgets() {
    let mut ok = String::from("// MARKER first\n");
    for i in 2..=80 {
        ok.push_str(&format!("let l{i} = {i};\n"));
    }
    ok.push_str("const LAST: &str = \"MARKER\";\n");

    let mut wide = format!("MARKER {}\n", "a".repeat(93));
    for _ in 1..40 {
        wide.push_str(&format!("{}\n", "b".repeat(100)));
    }

    let mut big = String::from("MARKER\n");
    while big.len() <= 512 * 1024 {
        big.push_str(&format!("{}\n", "z".repeat(99)));
    }
    let long = format!("MARKER {}\n", "x".repeat(3194));

    let ok_b = ok.into_bytes();
    let wide_b = wide.into_bytes();
    let big_b = big.into_bytes();
    let long_b = long.into_bytes();
    let files: Vec<(&str, &[u8])> = vec![
        ("ok.rs", ok_b.as_slice()),
        ("wide.rs", wide_b.as_slice()),
        ("empty.rs", b""),
        ("bin.rs", b"MARKER\0binary\n"),
        ("bad.rs", b"MARKER \xff\xfe\n"),
        ("long.rs", long_b.as_slice()),
        ("big.rs", big_b.as_slice()),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(ALPHA, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "MARKER", "k": 80}))
        .await;
    let hits = r["hits"].as_array().unwrap();
    let coords: BTreeSet<(&str, u64, u64)> = hits
        .iter()
        .map(|h| {
            (
                h["path"].as_str().unwrap(),
                h["start_line"].as_u64().unwrap(),
                h["end_line"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        coords,
        BTreeSet::from([("ok.rs", 1, 80), ("ok.rs", 81, 81), ("wide.rs", 1, 32),]),
        "{r}"
    );
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");

    let sha = fx.sha(ALPHA);
    for hit in hits {
        let path = hit["path"].as_str().unwrap();
        let start = hit["start_line"].as_u64().unwrap() as usize;
        let end = hit["end_line"].as_u64().unwrap() as usize;
        let expected: Vec<String> = fx.upstream_lines(ALPHA, sha, path)[start - 1..end].to_vec();
        let snippet: Vec<String> = hit["snippet"]
            .as_str()
            .unwrap()
            .split_inclusive('\n')
            .map(str::to_owned)
            .collect();
        assert_eq!(snippet, expected, "{hit}");
        let (status, read) = fx
            .read(
                GOOD_TOKEN,
                ALPHA,
                sha,
                path,
                Some(start as u32),
                Some(end as u32),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(read_text_lines(&read), expected, "{hit}");
    }
}

const FILTERS: &str = "example.com/acme/filters";

#[tokio::test]
async fn filters_apply_before_truncation() {
    let mut target = String::from("// FILTERWORD\n");
    for i in 0..39 {
        target.push_str(&format!("let target_filler_{i} = {i};\n"));
    }
    let mut target_py = String::from("// FILTERWORD\n");
    for i in 0..39 {
        target_py.push_str(&format!("target_filler_{i} = {i}\n"));
    }
    let mut target_txt = String::from("FILTERWORD\n");
    for i in 0..39 {
        target_txt.push_str(&format!("text_filler_{i}\n"));
    }

    let other_data: Vec<(String, Vec<u8>)> = (0..90)
        .map(|i| (format!("other/f{i:02}.rs"), b"FILTERWORD\n".to_vec()))
        .collect();
    let other_files: Vec<(&str, &[u8])> = other_data
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let target_b = target.into_bytes();
    let py_b = target_py.into_bytes();
    let txt_b = target_txt.into_bytes();
    let extra_files: Vec<(&str, &[u8])> = vec![
        ("src/target.rs", target_b.as_slice()),
        ("py/target.py", py_b.as_slice()),
        ("text/target.txt", txt_b.as_slice()),
    ];
    let mut files = other_files;
    files.extend(extra_files);
    let repos: Vec<support::RepoSpec<'_>> = vec![(FILTERS, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[FILTERS]).search_repos(Some(&[FILTERS]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, FILTERS).await;

    // Unfiltered: 90 short high-score docs fill the 80-candidate pool.
    let all = fx
        .search_ok(GOOD_TOKEN, json!({"query": "FILTERWORD", "k": 80}))
        .await;
    let hits = all["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 80, "{all}");
    assert!(
        hits.iter()
            .all(|h| h["path"].as_str().unwrap().starts_with("other/")),
        "{all}"
    );

    // Path prefix segments are matched whole and applied before the pool limit.
    let p = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "FILTERWORD", "path_prefix": "src"}),
        )
        .await;
    assert_eq!(p["hits"].as_array().unwrap().len(), 1, "{p}");
    assert_eq!(p["hits"][0]["path"], "src/target.rs", "{p}");
    let p = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "FILTERWORD", "path_prefix": "src/t"}),
        )
        .await;
    assert_eq!(p["hits"], json!([]), "partial segment must not match: {p}");
    let p = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "FILTERWORD", "path_prefix": "src/target.rs/"}),
        )
        .await;
    assert_eq!(
        p["hits"].as_array().unwrap().len(),
        1,
        "trailing slash is normalised: {p}"
    );
    let p = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "FILTERWORD", "path_prefix": "src/target.rs"}),
        )
        .await;
    assert_eq!(p["hits"].as_array().unwrap().len(), 1, "{p}");

    // Language filtering also happens before truncation.
    let py = fx
        .search_ok(GOOD_TOKEN, json!({"query": "FILTERWORD", "lang": "python"}))
        .await;
    assert_eq!(py["hits"].as_array().unwrap().len(), 1, "{py}");
    assert_eq!(py["hits"][0]["path"], "py/target.py", "{py}");
    assert_eq!(py["hits"][0]["lang"], "python", "{py}");
    let txt = fx
        .search_ok(GOOD_TOKEN, json!({"query": "FILTERWORD", "lang": "text"}))
        .await;
    assert_eq!(txt["hits"].as_array().unwrap().len(), 1, "{txt}");
    assert_eq!(txt["hits"][0]["path"], "text/target.txt", "{txt}");
    let both = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "FILTERWORD", "lang": "rust", "path_prefix": "src"}),
        )
        .await;
    assert_eq!(both["hits"].as_array().unwrap().len(), 1, "{both}");
    assert_eq!(both["hits"][0]["path"], "src/target.rs", "{both}");
}

const BUDGET_REPO: &str = "example.com/acme/budget";

#[tokio::test]
async fn strict_request_validation_and_output_budget() {
    let large_data: Vec<Vec<u8>> = (0..4)
        .map(|_| {
            let mut s = format!("BUDGETWORD {}\n", "p".repeat(70));
            for _ in 1..40 {
                s.push_str(&format!("{}\n", "q".repeat(79)));
            }
            s.into_bytes()
        })
        .collect();
    let large_names: Vec<String> = (0..4).map(|i| format!("large{i}.rs")).collect();
    let large_files: Vec<(&str, &[u8])> = large_names
        .iter()
        .zip(&large_data)
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let small = format!(
        "BUDGETWORD {}\n",
        (0..200)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let small_b = small.into_bytes();
    let mut files: Vec<(&str, &[u8])> = large_files;
    files.push(("small.rs", small_b.as_slice()));
    let repos: Vec<support::RepoSpec<'_>> = vec![(BUDGET_REPO, &files)];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[BUDGET_REPO]).search_repos(Some(&[BUDGET_REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, BUDGET_REPO).await;

    let invalid = [
        json!({}),
        json!({"query": ""}),
        json!({"query": "  \t\n"}),
        json!({"query": "BUDGETWORD", "repos": []}),
        json!({"query": "BUDGETWORD", "k": 0}),
        json!({"query": "BUDGETWORD", "k": 81}),
        json!({"query": "BUDGETWORD", "k": "many"}),
        json!({"query": "BUDGETWORD", "cursor": "eyJ2IjoxfQ"}),
        json!({"query": "BUDGETWORD", "rev": "HEAD"}),
        json!({"query": "BUDGETWORD", "bogus": true}),
        json!({"query": "BUDGETWORD", "mode": "bogus"}),
        json!({"query": "BUDGETWORD", "mode": "literal"}),
        json!({"query": "BUDGETWORD", "path_prefix": "/abs"}),
        json!({"query": "BUDGETWORD", "path_prefix": "../up"}),
        json!({"query": "BUDGETWORD", "path_prefix": "src//a"}),
        json!({"query": "BUDGETWORD", "path_prefix": ""}),
        json!({"query": "BUDGETWORD", "lang": "  "}),
        json!({"query": "BUDGETWORD", "repos": ["https://bad host/x"]}),
    ];
    for body in invalid {
        let (status, r) = fx.search(GOOD_TOKEN, body.clone()).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}: {r}");
        assert_eq!(r["error"]["code"], "invalid_argument", "{body}: {r}");
    }

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "BUDGETWORD", "k": 80}))
        .await;
    let hits = r["hits"].as_array().unwrap();
    let paths: Vec<&str> = hits.iter().map(|h| h["path"].as_str().unwrap()).collect();
    assert_eq!(
        hits.len(),
        4,
        "three large segments and the small one fit: {r}"
    );
    assert!(
        paths.contains(&"small.rs"),
        "skipped segment must not stop iteration: {r}"
    );
    assert_eq!(
        paths.iter().filter(|p| p.starts_with("large")).count(),
        3,
        "exactly one large segment is skipped whole: {r}"
    );
    let total: usize = hits
        .iter()
        .map(|h| h["snippet"].as_str().unwrap().chars().count())
        .sum();
    assert!(total <= 12_000, "snippet scalar budget exceeded: {total}");
    assert_eq!(
        r["diagnostics"]["warnings"],
        json!(["context_budget_truncated"]),
        "{r}"
    );
}

#[tokio::test]
async fn coverage_reports_ready_partial_and_not_ready() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("a.rs", b"COVER_WORD alpha\n")]),
        (BETA, &[("b.rs", b"COVER_WORD beta\n")]),
        (GAMMA, &[("g.rs", b"COVER_WORD gamma\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA, GAMMA])
        .search_repos(Some(&[ALPHA, BETA, GAMMA]));
    let fx = Fixture::new(repos, spec);

    // Nothing warmed/published yet.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "COVER_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "not_ready", "{r}");
    assert!(!fx.cache_dir.join("search").exists());

    // Explicitly targeted but unpublished is a normal empty response, not not_found.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "COVER_WORD", "repos": [GAMMA]}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "not_ready", "{r}");

    fx.warm(GOOD_TOKEN, ALPHA).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "COVER_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "partial", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["repo"], ALPHA, "{r}");

    fx.warm(GOOD_TOKEN, BETA).await;
    fx.warm(GOOD_TOKEN, GAMMA).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "COVER_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 3, "{r}");

    // Zero hits on a ready corpus is still ready.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "NO_SUCH_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
}

#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn text_from(&self, start: usize) -> String {
        let guard = self.0.lock().unwrap();
        String::from_utf8(guard[start.min(guard.len())..].to_vec()).unwrap()
    }
}

/// Installs one process-wide JSON subscriber; the test binary runs tests in parallel, and a
/// thread-local default would race with callsite interest cached by the other tests.
fn install_logs() -> &'static Captured {
    static LOGS: std::sync::OnceLock<Captured> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let c = Captured::default();
        let w = c.clone();
        let sub = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::set_global_default(sub).unwrap();
        c
    })
}

#[tokio::test]
async fn search_logs_use_token_id_and_omit_query_source_credentials_and_denied_repos() {
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"fn probe() { LOG_PROBE_9f3c(); }\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .tokens(vec![support::TokenSpec::new(
            "search-bot",
            GOOD_TOKEN,
            None,
        )])
        .extra("[[credentials]]\nprefix = \"example.com/acme\"\ntoken = \"cred-secret-XYZ\"");
    let fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    let logs = install_logs();
    let start = logs.len();
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "LOG_PROBE_9f3c"}))
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    let denied_repo = "example.com/acme/denied-probe";
    let (status, denied) = fx
        .search(
            GOOD_TOKEN,
            json!({"query": "LOG_PROBE_9f3c", "repos": [denied_repo]}),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{denied}");

    let text = logs.text_from(start);
    assert!(text.contains(r#""token":"search-bot""#), "{text}");
    assert!(text.contains(r#""primitive":"search_code""#), "{text}");
    for secret in [
        "LOG_PROBE",
        "log_probe",
        "fn probe()",
        "cred-secret-XYZ",
        denied_repo,
    ] {
        assert!(!text.contains(secret), "{secret:?} leaked to logs: {text}");
    }
}
