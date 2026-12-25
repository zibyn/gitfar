//! Search index writer guards and per-request repository inspection at the HTTP/admin seams.

mod support;

use std::time::{Duration, Instant};

use serde_json::Value;
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";
const BETA: &str = "example.com/acme/beta";

async fn search_status(fx: &Fixture) -> Value {
    let (status, text) = fx.admin_nowait("/status").await;
    assert_eq!(status, axum::http::StatusCode::OK, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    v["search"].clone()
}

#[tokio::test]
async fn rebuild_does_not_hold_another_repos_read_lock() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/a.rs", b"const A: &str = \"GUARD_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"GUARD_WORD\";\n")]),
    ];
    let mut spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let mut fx = Fixture::new(repos, spec.clone());
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    // Hold the later repo's write lock so the rebuild has to stop while processing it. Before the
    // fix, collecting ready repos took BETA's read lock first and kept it along with every other
    // target's guard, blocking writes to unrelated repos for the whole rebuild.
    let hold_beta = fx.cache.lock(BETA).write_owned().await;
    spec.search_extra = "trigrams = true".to_owned();
    fx.reload(spec);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = search_status(&fx).await;
        if status["running"] == true {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not start: {status}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Give the worker time to reach the blocked repo, so the pre-fix code is definitely holding
    // ALPHA's read guard while it waits on BETA.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let alpha_write =
        tokio::time::timeout(Duration::from_secs(5), fx.cache.lock(ALPHA).write_owned()).await;
    assert!(
        alpha_write.is_ok(),
        "rebuild must not hold another repo's read guard"
    );

    drop(alpha_write);
    drop(hold_beta);
    fx.cache.search_index().wait_idle().await;

    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["rules"], "words-v4+tri", "{status}");
    let r = fx
        .search_ok(GOOD_TOKEN, serde_json::json!({"query": "GUARD_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 2, "{r}");
}

#[tokio::test]
async fn search_skips_local_work_for_a_repo_without_a_usable_marker() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/a.rs", b"const A: &str = \"GUARD_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"GUARD_WORD\";\n")]),
    ];
    // Start with BETA warmed but outside the search inventory, so only ALPHA gets a marker.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA]));
    let mut fx = Fixture::new(repos, spec.clone());
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    // Hold BETA's write lock so enabling it cannot publish a marker yet, then add it to the
    // inventory. Before the fix, the request acquired BETA's read lock for every ready target even
    // though the snapshot has no usable marker for it, and so waited on this write lock.
    let hold_beta = fx.cache.lock(BETA).write_owned().await;
    let mut spec = spec;
    spec.search_repos = Some(vec![ALPHA.to_owned(), BETA.to_owned()]);
    fx.reload(spec);

    let (status, r) = tokio::time::timeout(
        Duration::from_secs(3),
        fx.request_nowait(
            "POST",
            "/v2/search_code",
            Some(GOOD_TOKEN),
            Some(serde_json::json!({"query": "GUARD_WORD"})),
        ),
    )
    .await
    .expect("search must not wait for a repo without a usable index marker");
    assert_eq!(status, axum::http::StatusCode::OK, "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "partial", "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["repo"], ALPHA, "{r}");

    drop(hold_beta);
    fx.cache.search_index().wait_idle().await;
    let r = fx
        .search_ok(GOOD_TOKEN, serde_json::json!({"query": "GUARD_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 2, "{r}");
}

#[cfg(feature = "search-eval")]
#[tokio::test]
async fn status_and_eval_summary_agree_on_lagging_repos() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/a.rs", b"const A: &str = \"GUARD_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"GUARD_WORD\";\n")]),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    let old = fx.sha(ALPHA).to_owned();
    let summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert_eq!(summary.ready_repos, 2);
    assert_eq!(summary.lagging_repos, 0);
    assert_eq!(summary.not_ready_repos, 0);

    // Move ALPHA's cached default branch to a new commit without publishing it in the index.
    let new = fx.commit_push(
        ALPHA,
        &[(
            "src/a.rs",
            Some(b"const A: &str = \"GUARD_WORD\";\n// moved\n"),
        )],
        "advance",
    );
    let bare = fx.cache.path(ALPHA);
    let remote = format!("file://{}", fx.upstream(ALPHA).display());
    support::git(
        &bare,
        &[
            "fetch",
            "-q",
            "--no-write-fetch-head",
            "--",
            &remote,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    assert_eq!(support::git(&bare, &["rev-parse", "HEAD"]).trim(), new);

    let r = fx
        .search_ok(GOOD_TOKEN, serde_json::json!({"query": "GUARD_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "partial", "{r}");
    let beta = fx.sha(BETA).to_owned();
    for hit in r["hits"].as_array().unwrap() {
        let expected = if hit["repo"] == ALPHA { &old } else { &beta };
        assert_eq!(hit["resolved_commit"], expected.as_str(), "{r}");
    }

    let status = search_status(&fx).await;
    assert_eq!(status["state"], "lagging", "{status}");
    assert_eq!(status["lagging_repos"], 1, "{status}");
    let summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert_eq!(summary.ready_repos, 1);
    assert_eq!(summary.lagging_repos, 1);
    assert_eq!(summary.not_ready_repos, 0);

    fx.cache.tick(12 * 60).await;
    let r = fx
        .search_ok(GOOD_TOKEN, serde_json::json!({"query": "GUARD_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert!(r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|hit| { hit["repo"] == ALPHA && hit["resolved_commit"] == new }));
}
