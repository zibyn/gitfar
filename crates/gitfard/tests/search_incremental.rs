//! Incremental search publication: unchanged files follow the new published commit while
//! changed files replace only their own segments, all observed through HTTP search and read.

mod support;

use serde_json::json;
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";

fn read_text_lines(read: &serde_json::Value) -> Vec<String> {
    read["text"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(|l| l.split_once('\t').unwrap().1.to_owned())
        .collect()
}

/// Rewrites `path` in a new loose commit on the cached bare repo's default branch, without
/// going through fetch or the search reconciler, and returns the commit id.
fn local_commit(fx: &Fixture, repo: &str, path: &str, content: &[u8]) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let bare = fx.cache.path(repo);
    let run = |args: &[&str], stdin: &[u8]| -> String {
        let mut child = Command::new("git")
            .current_dir(&bare)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let parent = run(&["rev-parse", "HEAD"], b"");
    let blob = run(&["hash-object", "-w", "--stdin"], content);
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut tree_input = format!("100644 blob {blob}\t{name}\n");
    if dir.is_empty() {
        let tree = run(&["mktree"], tree_input.as_bytes());
        let commit = run(&["commit-tree", &tree, "-p", &parent, "-m", "local"], b"");
        run(&["update-ref", "refs/heads/trunk", &commit], b"");
        return commit;
    }
    let subtree = run(&["mktree"], tree_input.as_bytes());
    tree_input = format!("040000 tree {subtree}\t{dir}\n");
    let tree = run(&["mktree"], tree_input.as_bytes());
    let commit = run(&["commit-tree", &tree, "-p", &parent, "-m", "local"], b"");
    run(&["update-ref", "refs/heads/trunk", &commit], b"");
    commit
}

#[tokio::test]
async fn local_head_change_waits_for_reconcile() {
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"const OLD: &str = \"OLD_WORD\";\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();

    let second = local_commit(
        &fx,
        ALPHA,
        "src/lib.rs",
        b"const NEW: &str = \"NEW_WORD\";\n",
    );
    assert_ne!(first, second);

    // A query observes the published view and reports lag; it does not publish the local change.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "partial", "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["resolved_commit"], first, "{r}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");

    // Periodic reconciliation publishes the local head.
    fx.cache.tick(12 * 60).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["resolved_commit"], second, "{r}");
    let old = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(old["hits"], json!([]), "{old}");
}

#[tokio::test]
async fn unchanged_hit_follows_published_commit() {
    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[
            (
                "src/keep.rs",
                b"const KEEP: &str = \"KEEP_WORD\";\nconst KEEP_AGAIN: &str = \"KEEP_WORD\";\n",
            ),
            ("src/change.rs", b"const CHANGE: &str = \"CHANGE_WORD\";\n"),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();

    let keep = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "KEEP_WORD"}))
        .await;
    let hits = keep["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{keep}");
    assert_eq!(hits[0]["path"], "src/keep.rs", "{keep}");
    assert_eq!(hits[0]["resolved_commit"], first, "{keep}");

    // One file changes; keep.rs is untouched in the new commit.
    let second = fx.commit_push(
        ALPHA,
        &[(
            "src/change.rs",
            Some(b"fn updated() { let changed = \"NEW_WORD\"; }\n"),
        )],
        "change one file",
    );
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    // The unchanged file still matches and now points at the newly resolved commit.
    let keep = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "KEEP_WORD"}))
        .await;
    assert_eq!(keep["diagnostics"]["coverage"], "ready", "{keep}");
    let hits = keep["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{keep}");
    assert_eq!(hits[0]["path"], "src/keep.rs", "{keep}");
    assert_eq!(hits[0]["resolved_commit"], second, "{keep}");
    let snippet = hits[0]["snippet"].as_str().unwrap();
    assert_eq!(
        snippet,
        fx.upstream_lines(ALPHA, &second, "src/keep.rs").join(""),
        "{keep}"
    );
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &second, "src/keep.rs", Some(1), Some(2))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(read["resolved_commit"], second);
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(ALPHA, &second, "src/keep.rs")
    );

    // The changed file's old segments are gone and the new ones are searchable at the new commit.
    let old = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "CHANGE_WORD"}))
        .await;
    assert_eq!(old["hits"], json!([]), "{old}");
    assert_eq!(old["diagnostics"]["coverage"], "ready", "{old}");
    let new = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    let hits = new["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{new}");
    assert_eq!(hits[0]["path"], "src/change.rs", "{new}");
    assert_eq!(hits[0]["resolved_commit"], second, "{new}");
    assert_eq!(
        hits[0]["snippet"].as_str().unwrap(),
        fx.upstream_lines(ALPHA, &second, "src/change.rs").join(""),
        "{new}"
    );

    // A new commit with an unchanged tree still advances the published marker.
    let third = commit_work(&mut fx, ALPHA, "empty commit");
    assert_ne!(third, second);
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");
    for word in ["KEEP_WORD", "NEW_WORD"] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": word}))
            .await;
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{word}: {r}");
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{word}: {r}");
        assert_eq!(hits[0]["resolved_commit"], third, "{word}: {r}");
    }
}

/// Commits the fixture work tree's current files and pushes the current branch upstream.
fn commit_work(fx: &mut Fixture, repo: &str, msg: &str) -> String {
    let work = fx.work(repo).to_path_buf();
    support::git(&work, &["add", "-A"]);
    support::git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "-qm",
            msg,
        ],
    );
    let sha = support::git(&work, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let branch = support::git(&work, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned();
    let upstream = fx.upstream(repo);
    support::git(
        &work,
        &[
            "push",
            "-q",
            upstream.to_str().unwrap(),
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    fx.shas.insert(repo.to_owned(), sha.clone());
    sha
}

const BETA: &str = "example.com/acme/beta";

#[tokio::test]
async fn rename_and_empty_tree_remove_old_hits() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let mut big = String::from("// BIG_WORD\n");
    while big.len() <= 512 * 1024 {
        big.push_str(&format!("{}\n", "z".repeat(99)));
    }
    let big = big.into_bytes();
    let initial: Vec<(&str, &[u8])> = vec![
        ("src/old_name.rs", b"// RENAME_WORD old\n"),
        ("src/delete.rs", b"// DELETE_WORD\n"),
        ("src/to_bin.rs", b"// BIN_WORD\n"),
        ("src/to_big.rs", b"// BIG_WORD\n"),
        ("src/type_change.rs", b"// TYPE_WORD\n"),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (ALPHA, &initial),
        (BETA, &[("src/old_name.rs", b"// RENAME_WORD beta\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA])
        .search_repos(Some(&[ALPHA, BETA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    let alpha_first = fx.sha(ALPHA).to_owned();
    let beta_first = fx.sha(BETA).to_owned();

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "RENAME_WORD"}))
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 2, "{r}");

    // Rename, delete, make binary, exceed the size cap, and turn a regular file into a symlink.
    let work = fx.work(ALPHA).to_path_buf();
    fs::remove_file(work.join("src/old_name.rs")).unwrap();
    fs::write(work.join("src/new_name.rs"), b"// RENAME_WORD renamed\n").unwrap();
    fs::remove_file(work.join("src/delete.rs")).unwrap();
    fs::write(work.join("src/to_bin.rs"), b"// BIN_WORD\0binary\n").unwrap();
    fs::write(work.join("src/to_big.rs"), &big).unwrap();
    fs::remove_file(work.join("src/type_change.rs")).unwrap();
    symlink("new_name.rs", work.join("src/type_change.rs")).unwrap();
    let alpha_second = commit_work(&mut fx, ALPHA, "rename and exclude");
    assert_ne!(alpha_second, alpha_first);
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "RENAME_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    let coords: std::collections::BTreeSet<(&str, &str, &str)> = r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["repo"].as_str().unwrap(),
                h["path"].as_str().unwrap(),
                h["resolved_commit"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        coords,
        std::collections::BTreeSet::from([
            (ALPHA, "src/new_name.rs", alpha_second.as_str()),
            (BETA, "src/old_name.rs", beta_first.as_str()),
        ]),
        "rename is delete+add; another repo's same path is unaffected: {r}"
    );
    let alpha_hit = r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["repo"] == ALPHA)
        .unwrap();
    assert_eq!(
        alpha_hit["snippet"].as_str().unwrap(),
        fx.upstream_lines(ALPHA, &alpha_second, "src/new_name.rs")
            .join("")
    );
    let (status, read) = fx
        .read(
            GOOD_TOKEN,
            ALPHA,
            &alpha_second,
            "src/new_name.rs",
            Some(1),
            Some(1),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(read["resolved_commit"], alpha_second);
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(ALPHA, &alpha_second, "src/new_name.rs")
    );

    for word in ["DELETE_WORD", "BIN_WORD", "BIG_WORD", "TYPE_WORD"] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"mode": "token", "query": word, "repos": [ALPHA]}),
            )
            .await;
        assert_eq!(r["hits"], json!([]), "{word} must lose old segments: {r}");
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{word}: {r}");
    }

    // An empty tree retires every hit and still advances the repo marker.
    let work = fx.work(ALPHA).to_path_buf();
    for path in [
        "src/new_name.rs",
        "src/to_bin.rs",
        "src/to_big.rs",
        "src/type_change.rs",
    ] {
        let _ = fs::remove_file(work.join(path));
    }
    let alpha_empty = commit_work(&mut fx, ALPHA, "empty tree");
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "RENAME_WORD", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(
        r["diagnostics"]["coverage"], "ready",
        "marker must advance to the empty tree: {r}"
    );
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "RENAME_WORD", "repos": [BETA]}),
        )
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], beta_first, "{r}");
    let (status, read) = fx
        .read(
            GOOD_TOKEN,
            ALPHA,
            &alpha_empty,
            "src/new_name.rs",
            Some(1),
            Some(1),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{read}");
}

#[tokio::test]
async fn failed_update_keeps_last_readable_commit() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"const OLD: &str = \"OLD_WORD\";\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();
    let before = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(before["hits"][0]["resolved_commit"], first, "{before}");

    // Make fetched objects loose so we can inject a real filesystem read failure on the target
    // blob in the cached bare repo while the published commit remains readable.
    let bare = fx.cache.path(ALPHA);
    support::git(&bare, &["config", "fetch.unpackLimit", "100000"]);
    let second = fx.commit_push(
        ALPHA,
        &[("src/lib.rs", Some(b"const NEW: &str = \"NEW_WORD\";\n"))],
        "newer",
    );
    let remote = format!("file://{}", fx.upstream(ALPHA).display());
    support::git(
        &bare,
        &[
            "fetch",
            "-q",
            "--prune",
            "--no-write-fetch-head",
            "--",
            &remote,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    let head = support::git(&bare, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    assert_eq!(head, second);
    let blob = support::git(&bare, &["rev-parse", &format!("{second}:src/lib.rs")])
        .trim()
        .to_owned();
    let blob_path = bare.join("objects").join(&blob[..2]).join(&blob[2..]);
    assert!(
        blob_path.exists(),
        "expected loose blob {}",
        blob_path.display()
    );
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o000)).unwrap();

    // Periodic reconcile fails to read the target blob, so the old readable commit stays live.
    fx.cache.tick(12 * 60).await;
    let old = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(old["diagnostics"]["coverage"], "partial", "{old}");
    let hits = old["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{old}");
    assert_eq!(hits[0]["resolved_commit"], first, "{old}");
    assert_eq!(
        hits[0]["snippet"].as_str().unwrap(),
        fx.upstream_lines(ALPHA, &first, "src/lib.rs").join(""),
        "{old}"
    );
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &first, "src/lib.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(ALPHA, &first, "src/lib.rs")
    );
    let missing = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(missing["hits"], json!([]), "{missing}");
    assert_eq!(missing["diagnostics"]["coverage"], "partial", "{missing}");

    // Recovery publishes the new commit; HTTP search and read match Git at that commit.
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o644)).unwrap();
    fx.cache.tick(12 * 60).await;
    let new = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(new["diagnostics"]["coverage"], "ready", "{new}");
    let hits = new["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{new}");
    assert_eq!(hits[0]["resolved_commit"], second, "{new}");
    assert_eq!(
        hits[0]["snippet"].as_str().unwrap(),
        fx.upstream_lines(ALPHA, &second, "src/lib.rs").join(""),
        "{new}"
    );
    let gone = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(gone["hits"], json!([]), "{gone}");
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &second, "src/lib.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(ALPHA, &second, "src/lib.rs")
    );

    // After a process-style reopen, the persisted index still serves the recovered commit once
    // the current access is verified.
    let fx = fx.reopen_cache().await;
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["resolved_commit"], second, "{r}");
    assert_eq!(
        hits[0]["snippet"].as_str().unwrap(),
        fx.upstream_lines(ALPHA, &second, "src/lib.rs").join(""),
        "{r}"
    );
    let (status, read) = fx
        .read(GOOD_TOKEN, ALPHA, &second, "src/lib.rs", Some(1), Some(1))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(ALPHA, &second, "src/lib.rs")
    );
}

#[tokio::test]
async fn failed_write_rolls_back_batch_and_recovers() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[
            ("src/remove.rs", b"const REMOVE: &str = \"REMOVE_WORD\";\n"),
            ("src/change.rs", b"const CHANGE: &str = \"CHANGE_WORD\";\n"),
            ("src/keep.rs", b"const KEEP: &str = \"KEEP_WORD\";\n"),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();

    let second = fx.commit_push(
        ALPHA,
        &[
            ("src/remove.rs", None),
            ("src/change.rs", Some(b"fn changed() { /* NEW_WORD */ }\n")),
        ],
        "remove and change",
    );

    // Make the search index directory unwritable so the commit fails after delete/add begin.
    let index_dir = fx.cache_dir.join("search");
    fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    // The old snapshot remains fully readable and the repo is reported as lagging.
    let keep = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "KEEP_WORD"}))
        .await;
    assert_eq!(keep["diagnostics"]["coverage"], "partial", "{keep}");
    assert_eq!(keep["hits"].as_array().unwrap().len(), 1, "{keep}");
    assert_eq!(keep["hits"][0]["resolved_commit"], first, "{keep}");
    let removed = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "REMOVE_WORD"}))
        .await;
    assert_eq!(removed["hits"].as_array().unwrap().len(), 1, "{removed}");
    assert_eq!(removed["hits"][0]["resolved_commit"], first, "{removed}");
    let new = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(new["hits"], json!([]), "{new}");

    // Once writes are possible again, the batch publishes atomically.
    fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fx.cache.tick(12 * 60).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "KEEP_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], second, "{r}");
    for word in ["REMOVE_WORD", "CHANGE_WORD"] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": word}))
            .await;
        assert_eq!(r["hits"], json!([]), "{word}: {r}");
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{word}: {r}");
    }
    let new = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(new["hits"].as_array().unwrap().len(), 1, "{new}");
    assert_eq!(new["hits"][0]["resolved_commit"], second, "{new}");
}

#[tokio::test]
async fn missing_baseline_rebuilds_and_unreadable_old_commit_is_hidden() {
    use std::fs;

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/old.rs", b"const OLD: &str = \"OLD_WORD\";\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();

    // Force-push an unrelated history so the published commit becomes unreachable.
    let work = fx.work(ALPHA).to_path_buf();
    support::git(&work, &["checkout", "-q", "--orphan", "fresh"]);
    fs::remove_file(work.join("src/old.rs")).unwrap();
    fs::write(
        work.join("src/new.rs"),
        b"const NEW: &str = \"NEW_WORD\";\n",
    )
    .unwrap();
    support::git(&work, &["add", "-A"]);
    support::git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "unrelated",
        ],
    );
    let second = support::git(&work, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let upstream = fx.upstream(ALPHA);
    support::git(
        &work,
        &[
            "push",
            "-q",
            "--force",
            upstream.to_str().unwrap(),
            "HEAD:refs/heads/trunk",
        ],
    );
    fx.shas.insert(ALPHA.to_owned(), second.clone());

    let bare = fx.cache.path(ALPHA);
    let remote = format!("file://{}", upstream.display());
    support::git(
        &bare,
        &[
            "fetch",
            "-q",
            "--prune",
            "--no-write-fetch-head",
            "--",
            &remote,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    );
    support::git(&bare, &["reflog", "expire", "--all", "--expire=now"]);
    support::git(&bare, &["gc", "-q", "--prune=now"]);
    let old = std::process::Command::new("git")
        .current_dir(&bare)
        .args(["cat-file", "-e", &format!("{first}^{{commit}}")])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!old.success(), "published baseline was not pruned: {first}");

    // The old commit is no longer readable, so its hits are hidden before reconciliation.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "not_ready", "{r}");

    // With the baseline gone, reconciliation rebuilds the whole repo at the new commit.
    fx.cache.tick(12 * 60).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "NEW_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    assert_eq!(hits[0]["path"], "src/new.rs", "{r}");
    assert_eq!(hits[0]["resolved_commit"], second, "{r}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "OLD_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
}

#[tokio::test]
async fn stale_forced_and_renamed_heads_converge() {
    use std::fs;

    let repos: support::Repos<'_> =
        &[(ALPHA, &[("src/lib.rs", b"const V: &str = \"V1_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();

    // Two commits before one refresh: repeated triggers converge to the latest local head.
    let second = fx.commit_push(
        ALPHA,
        &[("src/lib.rs", Some(b"const V: &str = \"V2_WORD\";\n"))],
        "second",
    );
    let third = fx.commit_push(
        ALPHA,
        &[("src/lib.rs", Some(b"const V: &str = \"V3_WORD\";\n"))],
        "third",
    );
    assert_ne!(first, second);
    assert_ne!(second, third);
    for _ in 0..2 {
        let (status, listing) = fx
            .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
            .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{listing}");
    }
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "V3_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], third, "{r}");
    for old in ["V1_WORD", "V2_WORD"] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": old}))
            .await;
        assert_eq!(r["hits"], json!([]), "{old}: {r}");
    }

    // Force-push an unrelated history; the next refresh converges onto it.
    let work = fx.work(ALPHA).to_path_buf();
    support::git(&work, &["checkout", "-q", "--orphan", "fresh"]);
    fs::remove_file(work.join("src/lib.rs")).unwrap();
    fs::write(
        work.join("src/force.rs"),
        b"const F: &str = \"FORCE_WORD\";\n",
    )
    .unwrap();
    support::git(&work, &["add", "-A"]);
    support::git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "forced",
        ],
    );
    let fourth = support::git(&work, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let upstream = fx.upstream(ALPHA);
    support::git(
        &work,
        &[
            "push",
            "-q",
            "--force",
            upstream.to_str().unwrap(),
            "HEAD:refs/heads/trunk",
        ],
    );
    fx.shas.insert(ALPHA.to_owned(), fourth.clone());
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "FORCE_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], fourth, "{r}");
    assert_eq!(r["hits"][0]["path"], "src/force.rs", "{r}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "V3_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");

    // Rename the upstream default branch and advance it on the new branch.
    support::git(&work, &["checkout", "-q", "fresh"]);
    support::git(&work, &["branch", "-m", "fresh", "main"]);
    fs::write(
        work.join("src/force.rs"),
        b"const R: &str = \"RENAMED_WORD\";\n",
    )
    .unwrap();
    support::git(&work, &["add", "-A"]);
    support::git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "renamed branch commit",
        ],
    );
    let fifth = support::git(&work, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    support::git(&upstream, &["branch", "-m", "trunk", "main"]);
    support::git(
        &work,
        &[
            "push",
            "-q",
            upstream.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    fx.shas.insert(ALPHA.to_owned(), fifth.clone());
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "RENAMED_WORD"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["resolved_commit"], fifth, "{r}");
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "FORCE_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
}

#[tokio::test]
async fn revoked_credential_hides_hits_and_explicit_target_is_unavailable() {
    use std::os::unix::fs::PermissionsExt;

    let guard_tmp = tempfile::tempdir().unwrap();
    let revoked = guard_tmp.path().join("revoked");
    let wrapper = guard_tmp.path().join("auth-git");
    std::fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
case " $* " in *" fetch "*)
  if [ -e '{}' ]; then
    echo "fatal: Authentication failed for 'https://example.com/'" >&2
    exit 128
  fi;;
esac
exec git "$@"
"#,
            revoked.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[("src/lib.rs", b"const AUTH: &str = \"AUTH_WORD\";\n")],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let fx = Fixture::new_with_git(repos, spec, &wrapper);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let before = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "AUTH_WORD"}))
        .await;
    assert_eq!(before["hits"].as_array().unwrap().len(), 1, "{before}");

    // The current access method now fails authentication.
    std::fs::write(&revoked, "").unwrap();
    fx.cache.refresh(ALPHA, None).await;

    // Implicit searches omit the unavailable repo and disclose only coverage.
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "AUTH_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "not_ready", "{r}");

    // An explicitly authorised target reports upstream_unavailable.
    let (status, denied) = fx
        .search(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "AUTH_WORD", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY, "{denied}");
    assert_eq!(denied["error"]["code"], "upstream_unavailable", "{denied}");

    // Restoring the credential makes the indexed commit available again.
    std::fs::remove_file(&revoked).unwrap();
    fx.cache.refresh(ALPHA, None).await;
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "AUTH_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
}

fn documents_for(cache_dir: &std::path::Path, repo: &str) -> usize {
    let index = tantivy::Index::open_in_dir(cache_dir.join("search")).unwrap();
    let reader = index.reader().unwrap();
    let schema = index.schema();
    let repo_field = schema.get_field("repo").unwrap();
    let q = tantivy::query::TermQuery::new(
        tantivy::Term::from_field_text(repo_field, repo),
        tantivy::schema::IndexRecordOption::Basic,
    );
    reader
        .searcher()
        .search(&q, &tantivy::collector::Count)
        .unwrap()
}

#[tokio::test]
async fn removed_list_and_missing_repo_delete_index_documents() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("a.rs", b"const A: &str = \"A_WORD\";\n")]),
        (BETA, &[("b.rs", b"const B: &str = \"B_WORD\";\n")]),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    assert_eq!(documents_for(&fx.cache_dir, ALPHA), 2);
    assert_eq!(documents_for(&fx.cache_dir, BETA), 2);

    // Removing a repo from the search list asynchronously deletes its marker and chunks.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[BETA]));
    fx.reload(spec);
    fx.cache.search_index().wait_idle().await;
    assert_eq!(documents_for(&fx.cache_dir, ALPHA), 0);
    assert_eq!(documents_for(&fx.cache_dir, BETA), 2);
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "B_WORD"}))
        .await;
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    let (status, body) = fx
        .search(GOOD_TOKEN, json!({"mode": "token", "query": "A_WORD"}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["hits"], json!([]), "{body}");

    // A repo that disappears from the cache (淘汰) has its index documents removed too.
    std::fs::remove_dir_all(fx.cache.path(BETA)).unwrap();
    fx.cache.schedule_search_repo(BETA);
    fx.cache.search_index().wait_idle().await;
    assert_eq!(documents_for(&fx.cache_dir, BETA), 0);
    let r = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "B_WORD"}))
        .await;
    assert_eq!(r["hits"], json!([]), "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "not_ready", "{r}");
}

#[tokio::test]
async fn concurrent_queries_never_mix_old_segments_with_new_commit() {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let names: Vec<String> = (0..120).map(|i| format!("src/f{i:03}.rs")).collect();
    let old_data: Vec<Vec<u8>> = (0..120)
        .map(|i| format!("// COMMON_WORD old {i}\n").into_bytes())
        .collect();
    let old_files: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&old_data)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> = vec![(ALPHA, &old_files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();
    assert_eq!(
        fx.search_ok(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "COMMON_WORD", "k": 80})
        )
        .await["hits"]
            .as_array()
            .unwrap()
            .len(),
        80
    );

    let new_data: Vec<Vec<u8>> = (0..120)
        .map(|i| format!("// COMMON_WORD new {i}\n").into_bytes())
        .collect();
    let updates: Vec<(&str, Option<&[u8]>)> = names
        .iter()
        .zip(&new_data)
        .map(|(n, d)| (n.as_str(), Some(d.as_slice())))
        .collect();
    let second = fx.commit_push(ALPHA, &updates, "change all");
    assert_ne!(first, second);

    // Fetch moves local HEAD and queues the background publication; queries run concurrently
    // with the writer and must each see one complete snapshot.
    fx.cache.refresh(ALPHA, None).await;
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let (config, cache) = (fx.config.clone(), fx.cache.clone());
        tasks.push(tokio::spawn(async move {
            let body = json!({"mode": "token", "query": "COMMON_WORD", "k": 80}).to_string();
            let req = Request::builder()
                .method("POST")
                .uri("/v2/search_code")
                .header("authorization", format!("Bearer {GOOD_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let resp = gitfard::http::router(config, cache)
                .oneshot(req)
                .await
                .unwrap();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }));
    }
    let mut seen = std::collections::BTreeSet::new();
    for task in tasks {
        let r = task.await.unwrap();
        let coverage = r["diagnostics"]["coverage"].as_str().unwrap();
        assert!(
            coverage == "ready" || coverage == "partial",
            "coverage: {r}"
        );
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 80, "{r}");
        let commit = hits[0]["resolved_commit"].as_str().unwrap().to_owned();
        assert!(commit == first || commit == second, "{commit}");
        for hit in hits {
            assert_eq!(hit["resolved_commit"], commit, "{r}");
            let path = hit["path"].as_str().unwrap();
            let expected = fx.upstream_lines(ALPHA, &commit, path).join("");
            assert_eq!(
                hit["snippet"].as_str().unwrap(),
                expected,
                "snippet from a different commit than {commit}: {hit}"
            );
        }
        seen.insert(commit);
    }
    fx.cache.search_index().wait_idle().await;
    assert!(!seen.is_empty());
    let final_r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"mode": "token", "query": "COMMON_WORD", "k": 80}),
        )
        .await;
    assert_eq!(final_r["diagnostics"]["coverage"], "ready", "{final_r}");
    assert_eq!(final_r["hits"][0]["resolved_commit"], second, "{final_r}");
}

#[tokio::test]
async fn unreadable_index_keeps_old_view_and_recovers_marker() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let repos: support::Repos<'_> = &[(
        ALPHA,
        &[
            ("src/a.rs", b"const A: &str = \"AA_WORD\";\n"),
            ("src/b.rs", b"const B: &str = \"BB_WORD\";\n"),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .extra("branch_ttl = \"0s\"");
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let first = fx.sha(ALPHA).to_owned();
    let second = fx.commit_push(
        ALPHA,
        &[("src/a.rs", Some(b"const A: &str = \"CC_WORD\";\n"))],
        "change a",
    );

    // Write and execute are allowed so the commit can persist, but reads fail; the published
    // reader view must stay readable and lagging until recovery verifies the persisted marker.
    let index_dir = fx.cache_dir.join("search");
    fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o300)).unwrap();
    let (status, listing) = fx
        .call(GOOD_TOKEN, "/v1/list", json!({"repo": ALPHA}))
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{listing}");

    let old = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "AA_WORD"}))
        .await;
    assert_eq!(old["diagnostics"]["coverage"], "partial", "{old}");
    assert_eq!(old["hits"][0]["resolved_commit"], first, "{old}");
    let keep = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "BB_WORD"}))
        .await;
    assert_eq!(keep["hits"].as_array().unwrap().len(), 1, "{keep}");
    assert_eq!(keep["hits"][0]["resolved_commit"], first, "{keep}");

    fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fx.cache.tick(12 * 60).await;
    for (word, path) in [("CC_WORD", "src/a.rs"), ("BB_WORD", "src/b.rs")] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": word}))
            .await;
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{word}: {r}");
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{word}: {r}");
        assert_eq!(hits[0]["path"], path, "{word}: {r}");
        assert_eq!(hits[0]["resolved_commit"], second, "{word}: {r}");
    }
    let gone = fx
        .search_ok(GOOD_TOKEN, json!({"mode": "token", "query": "AA_WORD"}))
        .await;
    assert_eq!(gone["hits"], json!([]), "{gone}");
}
