//! Search index operations: disk accounting, background rebuild/switch/rollback, admin state and
//! the low-disk / restart drill.

mod support;

use std::path::Path;

use support::{ConfigSpec, Fixture, GOOD_TOKEN, SCOPED_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";
const BETA: &str = "example.com/acme/beta";
const KEEP: &str = "example.com/acme/keep";
const SCOPE: &str = "example.com/acme/scope";
const LISTED: &str = "example.com/acme/listed";
const GONE: &str = "example.com/acme/gone";
const STALE: &str = "example.com/acme/stale";

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Apparent bytes of every persistent index directory in the cache dir (symlinks are pointers,
/// not data, and `repos/` and `tmp/` are not part of the index).
fn index_bytes(cache_dir: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(cache_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name == "search" || name.starts_with("search.")) {
            continue;
        }
        let meta = std::fs::symlink_metadata(entry.path()).unwrap();
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        total += dir_size(&entry.path());
    }
    total
}

async fn disk_used(fx: &Fixture) -> u64 {
    let (status, text) = fx.admin("/status").await;
    assert_eq!(status, axum::http::StatusCode::OK, "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["disk"]["used"].as_u64().unwrap()
}

#[tokio::test]
async fn index_bytes_count_toward_budget() {
    let repos: support::Repos<'_> = &[
        (ALPHA, &[("src/a.rs", b"const A: &str = \"A_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"B_WORD\";\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA, BETA]));
    let mut fx = Fixture::new(repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    let r = fx
        .search_ok(GOOD_TOKEN, serde_json::json!({"query": "A_WORD"}))
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");

    let repo_a = dir_size(&fx.cache.path(ALPHA));
    let repo_b = dir_size(&fx.cache.path(BETA));
    let index = index_bytes(&fx.cache_dir);
    assert!(index > 0, "index directory must have data");
    assert!(
        repo_a + repo_b + index - 1 > repo_a + repo_b,
        "index bytes must be large enough to push over budget"
    );
    assert_eq!(
        disk_used(&fx).await,
        repo_a + repo_b + index,
        "disk used must include the index without double counting"
    );

    // Budget fits the two repos alone, but not the repos plus the persistent index.
    let budget = repo_a + repo_b + index - 1;
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA, BETA]))
        .disk_budget(&format!("{budget}B"));
    fx.reload(spec);
    fx.cache.tick(12 * 60).await;
    fx.cache.search_index().wait_idle().await;

    assert!(fx.cache.path(ALPHA).exists(), "warm_list repo stays");
    assert!(
        !fx.cache.path(BETA).exists(),
        "LRU repo must be evicted once index bytes count toward disk_budget"
    );
    let used = disk_used(&fx).await;
    let repo_a = dir_size(&fx.cache.path(ALPHA));
    let index = index_bytes(&fx.cache_dir);
    assert_eq!(
        used,
        repo_a + index,
        "retained index bytes must be counted exactly once after eviction"
    );
}

/// Rewrites one repo's persisted rule marker, simulating a persisted index built under an older
/// rule generation while leaving its chunks in place.
fn poison_rules(cache_dir: &Path, repo: &str, rules: &str) {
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
        .search(&state_query, &TopDocs::with_limit(64).order_by_score())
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
    let mut writer = support::open_index_writer(&index, 50_000_000);
    writer.delete_term(Term::from_field_text(field("file_key"), &state_key));
    let mut new_state = TantivyDocument::new();
    new_state.add_text(field("kind"), "state");
    new_state.add_text(field("repo"), repo);
    new_state.add_text(field("file_key"), &state_key);
    new_state.add_text(field("commit"), &commit);
    new_state.add_text(field("rules"), rules);
    new_state.add_text(field("stats"), &stats);
    writer.add_document(new_state).unwrap();
    writer.commit().unwrap();
}

async fn search_status(fx: &Fixture) -> serde_json::Value {
    let (status, text) = fx.admin_nowait("/status").await;
    assert_eq!(status, axum::http::StatusCode::OK, "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["search"].clone()
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().flatten() {
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Every directory entry under `search.generations/`, including builds and incomplete dirs.
fn generation_entries(cache_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(cache_dir.join("search.generations"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Complete `gen-*` directories, ordered by generation number.
fn complete_generations(cache_dir: &Path) -> Vec<String> {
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

fn link_generation(cache_dir: &Path) -> String {
    std::fs::read_link(cache_dir.join("search"))
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn assert_no_manifest(cache_dir: &Path) {
    assert!(
        !cache_dir.join("search.manifest.json").exists(),
        "index generations must be derived from the search link and directories, not a manifest"
    );
}

#[tokio::test]
async fn restart_recovery_picks_highest_generation_numerically() {
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let active = search_status(&fx).await["generation"]
        .as_str()
        .expect("active generation")
        .to_owned();

    // After an unclean stop the active symlink is gone, leaving complete generation directories
    // plus an incomplete generation and a crashed build; gen-10 is newer than gen-9 but sorts
    // before it as text. Recovery picks gen-10, repairs the link, retains gen-9 as rollback and
    // removes every other directory.
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let gens = cache_dir.join("search.generations");
            let source = gens.join(&active);
            copy_dir(&source, &gens.join("gen-9"));
            copy_dir(&source, &gens.join("gen-10"));
            std::fs::create_dir_all(gens.join("gen-8")).unwrap();
            std::fs::create_dir_all(gens.join("build-11")).unwrap();
            std::fs::remove_file(cache_dir.join("search")).unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;

    let status = search_status(&fx).await;
    assert_eq!(
        status["generation"], "gen-10",
        "recovery must pick the highest numeric generation: {status}"
    );
    assert_eq!(status["rollback_available"], true, "{status}");
    assert_eq!(link_generation(&fx.cache_dir), "gen-10");
    assert_eq!(
        generation_entries(&fx.cache_dir),
        vec!["gen-10", "gen-9"],
        "recovery must keep only the active generation and the highest other complete one"
    );
    assert_no_manifest(&fx.cache_dir);
    fx.cache.refresh(ALPHA, None).await;
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "ALPHA_WORD"}),
        )
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["repo"], ALPHA, "{r}");

    // An invalid symlink is also repaired to the highest complete generation, retaining gen-9.
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let link = cache_dir.join("search");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink("search.generations/gen-404", &link).unwrap();
            std::fs::create_dir_all(cache_dir.join("search.generations/build-12")).unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;
    let status = search_status(&fx).await;
    assert_eq!(status["generation"], "gen-10", "{status}");
    assert_eq!(status["rollback_available"], true, "{status}");
    assert_eq!(link_generation(&fx.cache_dir), "gen-10");
    assert_eq!(generation_entries(&fx.cache_dir), vec!["gen-10", "gen-9"]);
    assert_no_manifest(&fx.cache_dir);
}

#[tokio::test]
async fn recover_uses_valid_link_and_retains_highest_other_generation() {
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let active = link_generation(&fx.cache_dir);

    // The link points at the older generation while newer complete directories and a crashed
    // build linger. The link is authoritative, and the highest other complete dir is retained.
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let gens = cache_dir.join("search.generations");
            let source = gens.join(&active);
            copy_dir(&source, &gens.join("gen-4"));
            copy_dir(&source, &gens.join("gen-5"));
            std::fs::create_dir_all(gens.join("build-6")).unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;

    let status = search_status(&fx).await;
    assert_eq!(status["generation"], active.as_str(), "{status}");
    assert_eq!(status["rollback_available"], true, "{status}");
    assert_eq!(link_generation(&fx.cache_dir), active);
    assert_eq!(
        generation_entries(&fx.cache_dir),
        vec![active.as_str(), "gen-5"]
    );
    assert_no_manifest(&fx.cache_dir);
    fx.cache.refresh(ALPHA, None).await;
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "ALPHA_WORD"}),
        )
        .await;
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
}

#[tokio::test]
async fn recover_cleans_remnants_without_complete_generation() {
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let active = link_generation(&fx.cache_dir);

    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let gens = cache_dir.join("search.generations");
            std::fs::remove_dir_all(gens.join(&active)).unwrap();
            std::fs::create_dir_all(gens.join("gen-2")).unwrap();
            std::fs::write(gens.join("gen-2/incomplete"), b"partial").unwrap();
            std::fs::create_dir_all(gens.join("build-3")).unwrap();
            let link = cache_dir.join("search");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink("search.generations/gen-404", &link).unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;

    let status = search_status(&fx).await;
    assert_eq!(status["generation"], serde_json::Value::Null, "{status}");
    assert_eq!(status["rollback_available"], false, "{status}");
    assert_eq!(status["index_bytes"]["total"], 0, "{status}");
    assert!(
        std::fs::symlink_metadata(fx.cache_dir.join("search")).is_err(),
        "broken link must be removed when no complete generation exists"
    );
    assert!(
        !fx.cache_dir.join("search.generations").exists(),
        "incomplete generations and builds must be removed"
    );
    assert_no_manifest(&fx.cache_dir);
}

fn metric(text: &str, series: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(series)?.strip_prefix(' ')?;
        rest.parse().ok()
    })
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
    let tree_input = format!("100644 blob {blob}\t{name}\n");
    if dir.is_empty() {
        let tree = run(&["mktree"], tree_input.as_bytes());
        let commit = run(&["commit-tree", &tree, "-p", &parent, "-m", "local"], b"");
        run(&["update-ref", "refs/heads/trunk", &commit], b"");
        return commit;
    }
    let subtree = run(&["mktree"], tree_input.as_bytes());
    let root_tree = run(
        &["mktree"],
        format!("040000 tree {subtree}\t{dir}\n").as_bytes(),
    );
    let commit = run(
        &["commit-tree", &root_tree, "-p", &parent, "-m", "local"],
        b"",
    );
    run(&["update-ref", "refs/heads/trunk", &commit], b"");
    commit
}

fn read_text_lines(read: &serde_json::Value) -> Vec<String> {
    read["text"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(|l| l.split_once('\t').unwrap().1.to_owned())
        .collect()
}

#[tokio::test]
async fn rebuild_preserves_pinned_reads() {
    let alpha_data: Vec<Vec<u8>> = (0..250)
        .map(|i| format!("pub fn alpha_{i}() {{ let _ = \"ALPHA_WORD\"; }}\n").into_bytes())
        .collect();
    let alpha_names: Vec<String> = (0..250).map(|i| format!("src/f{i:03}.rs")).collect();
    let alpha_files: Vec<(&str, &[u8])> = alpha_names
        .iter()
        .zip(&alpha_data)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (ALPHA, &alpha_files),
        (
            BETA,
            &[("src/keep.rs", b"pub fn keep() { let _ = \"BETA_WORD\"; }\n")],
        ),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    let before = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "BETA_WORD", "repos": [BETA]}),
        )
        .await;
    let hit = &before["hits"][0];
    let pinned_commit = hit["resolved_commit"].as_str().unwrap().to_owned();
    let expected_snippet = hit["snippet"].as_str().unwrap().to_owned();
    assert_eq!(fx.sha(BETA), pinned_commit);

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_rules(cache_dir, ALPHA, "words-old"))
        .await;

    // Verify both cached repos under the current access method; each successful fetch schedules
    // the background writer, which sees ALPHA's incompatible rule marker and rebuilds.
    tokio::join!(fx.cache.refresh(ALPHA, None), fx.cache.refresh(BETA, None));

    let mut saw_building = false;
    let mut saw_building_bytes = false;
    let mut consistent_hits = 0usize;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let status = search_status(&fx).await;
        if status["state"] == "building" || status["building"] == true {
            saw_building = true;
        }
        if status["index_bytes"]["building"].as_u64().unwrap_or(0) > 0 {
            saw_building_bytes = true;
            let total = status["index_bytes"]["total"].as_u64().unwrap();
            let sum = status["index_bytes"]["active"].as_u64().unwrap()
                + status["index_bytes"]["building"].as_u64().unwrap()
                + status["index_bytes"]["rollback"].as_u64().unwrap();
            assert!(total >= sum, "index bytes must not double count: {status}");
        }
        let (http, r) = fx
            .request_nowait(
                "POST",
                "/v2/search_code",
                Some(GOOD_TOKEN),
                Some(serde_json::json!({
                    "mode": "token",
                    "query": "BETA_WORD",
                    "repos": [BETA]
                })),
            )
            .await;
        assert_eq!(http, axum::http::StatusCode::OK, "{r}");
        let hits = r["hits"].as_array().unwrap();
        if hits.len() == 1 {
            assert_eq!(hits[0]["resolved_commit"], pinned_commit, "{r}");
            assert_eq!(hits[0]["snippet"], expected_snippet, "{r}");
            consistent_hits += 1;
        } else {
            assert!(hits.is_empty(), "{r}");
        }
        let (read_status, read) = fx
            .request_nowait(
                "POST",
                "/v1/read",
                Some(GOOD_TOKEN),
                Some(serde_json::json!({
                    "repo": BETA,
                    "rev": pinned_commit,
                    "path": "src/keep.rs"
                })),
            )
            .await;
        assert_eq!(read_status, axum::http::StatusCode::OK, "{read}");
        assert_eq!(
            read_text_lines(&read),
            fx.upstream_lines(BETA, &pinned_commit, "src/keep.rs")
        );
        assert_eq!(
            fx.admin_nowait("/readyz").await.0,
            axum::http::StatusCode::OK,
            "index rebuild must not remove single-repo readiness"
        );
        let idle = tokio::time::timeout(
            std::time::Duration::from_millis(5),
            fx.cache.search_index().wait_idle(),
        )
        .await
        .is_ok();
        if idle && consistent_hits > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rebuild did not settle; status: {status}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(
        saw_building,
        "admin state must report building while a rule rebuild runs"
    );
    assert!(
        saw_building_bytes,
        "in-progress build directory bytes must be counted during a rebuild"
    );
    assert!(
        consistent_hits > 1,
        "observed {consistent_hits} consistent responses"
    );

    let rebuilt = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "definition", "query": "alpha_123", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(rebuilt["diagnostics"]["coverage"], "ready", "{rebuilt}");
    assert_eq!(rebuilt["hits"].as_array().unwrap().len(), 1, "{rebuilt}");

    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(
        status["rollback_available"], true,
        "a successful switch must retain the previous generation for rollback: {status}"
    );

    // Pinned read-back at the commit handed to clients before the switch still works.
    let (read_status, read) = fx
        .request(
            "POST",
            "/v1/read",
            Some(GOOD_TOKEN),
            Some(serde_json::json!({
                "repo": BETA,
                "rev": pinned_commit,
                "path": "src/keep.rs"
            })),
        )
        .await;
    assert_eq!(read_status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(BETA, &pinned_commit, "src/keep.rs")
    );
}

async fn replace_repo_with_orphan(fx: &Fixture, repo: &str, path: &str, word: &str) {
    use std::fs;
    let work = fx.work(repo).to_path_buf();
    support::git(&work, &["checkout", "-q", "--orphan", "fresh"]);
    let _ = fs::remove_file(work.join(path));
    fs::write(work.join("src/replaced.rs"), format!("// {word}\n")).unwrap();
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
            "orphan",
        ],
    );
    let upstream = fx.upstream(repo);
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
    let bare = fx.cache.path(repo);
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
}

#[tokio::test]
async fn rollback_obeys_current_scope() {
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (
            KEEP,
            &[("src/keep.rs", b"const KEEP: &str = \"KEEP_WORD\";\n")],
        ),
        (
            SCOPE,
            &[("src/scope.rs", b"const SCOPE: &str = \"SCOPE_WORD\";\n")],
        ),
        (
            LISTED,
            &[("src/listed.rs", b"const LISTED: &str = \"LISTED_WORD\";\n")],
        ),
        (
            GONE,
            &[("src/gone.rs", b"const GONE: &str = \"GONE_WORD\";\n")],
        ),
        (
            STALE,
            &[("src/stale.rs", b"const STALE: &str = \"STALE_WORD\";\n")],
        ),
    ];
    let all = [KEEP, SCOPE, LISTED, GONE, STALE];
    let spec = ConfigSpec::new(&["example.com/acme"], &all)
        .search_repos(Some(&all))
        .tokens(vec![
            support::TokenSpec::global(),
            support::TokenSpec::new("keep-only", SCOPED_TOKEN, Some(&[KEEP])),
        ]);
    let fx = Fixture::new(&repos, spec);
    for url in all {
        fx.warm(GOOD_TOKEN, url).await;
    }
    let keep_initial = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "KEEP_WORD", "repos": [KEEP]}),
        )
        .await;
    assert_eq!(
        keep_initial["hits"].as_array().unwrap().len(),
        1,
        "{keep_initial}"
    );
    let keep_sha = keep_initial["hits"][0]["resolved_commit"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_generation = link_generation(&fx.cache_dir);
    assert_no_manifest(&fx.cache_dir);

    // An old-rule marker on one enabled repo forces a whole-index rebuild into a new generation,
    // retaining the first generation as the rollback directory.
    let fx = fx
        .reopen_cache_after(|cache_dir| poison_rules(cache_dir, STALE, "words-old"))
        .await;
    let mut fx = fx;
    tokio::join!(
        fx.cache.refresh(KEEP, None),
        fx.cache.refresh(SCOPE, None),
        fx.cache.refresh(LISTED, None),
        fx.cache.refresh(GONE, None),
        fx.cache.refresh(STALE, None)
    );
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;

    let rebuilt = search_status(&fx).await;
    assert_eq!(rebuilt["rollback_available"], true, "{rebuilt}");
    let current_generation = link_generation(&fx.cache_dir);
    assert_ne!(current_generation, first_generation);
    let generations = complete_generations(&fx.cache_dir);
    assert_eq!(
        generations,
        vec![first_generation.clone(), current_generation.clone()],
        "switch must retain exactly the active generation and the previous one"
    );
    assert_eq!(generation_entries(&fx.cache_dir), generations);
    let previous_generation = generations
        .into_iter()
        .find(|g| g != &current_generation)
        .expect("previous generation retained");
    assert_eq!(previous_generation, first_generation);
    assert_no_manifest(&fx.cache_dir);

    // Tighten the current inventory and token scope, then roll back to the retained directory
    // by pointing the active link at it while the instance is stopped.
    let current = [KEEP, SCOPE, GONE];
    let spec = ConfigSpec::new(&["example.com/acme"], &current)
        .search_repos(Some(&current))
        .tokens(vec![
            support::TokenSpec::global(),
            support::TokenSpec::new("keep-only", SCOPED_TOKEN, Some(&[KEEP])),
        ]);
    fx.reload(spec);
    let original_active = current_generation.clone();
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let link = cache_dir.join("search");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(format!("search.generations/{previous_generation}"), &link)
                .unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;

    tokio::join!(
        fx.cache.refresh(KEEP, None),
        fx.cache.refresh(SCOPE, None),
        fx.cache.refresh(GONE, None)
    );
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;

    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["generation"], previous_generation, "{status}");
    assert_eq!(status["rollback_available"], true, "{status}");
    assert_eq!(link_generation(&fx.cache_dir), previous_generation);
    let rolled_generations = complete_generations(&fx.cache_dir);
    assert_eq!(
        rolled_generations,
        vec![previous_generation.clone(), original_active.clone()],
        "manual link rollback must keep the original active generation as the new rollback"
    );
    assert_no_manifest(&fx.cache_dir);

    // The rolled-back directory still serves current-rule content whose authorization holds.
    let keep = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "KEEP_WORD"}),
        )
        .await;
    assert_eq!(keep["hits"].as_array().unwrap().len(), 1, "{keep}");
    assert_eq!(keep["hits"][0]["repo"], KEEP, "{keep}");
    assert_eq!(keep["hits"][0]["resolved_commit"], keep_sha, "{keep}");
    let (read_status, read) = fx
        .read(GOOD_TOKEN, KEEP, &keep_sha, "src/keep.rs", Some(1), Some(1))
        .await;
    assert_eq!(read_status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(KEEP, &keep_sha, "src/keep.rs")
    );

    // Content indexed while a repo was in scope is visible to a global token...
    let scope_global = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "SCOPE_WORD"}),
        )
        .await;
    assert_eq!(
        scope_global["hits"].as_array().unwrap().len(),
        1,
        "{scope_global}"
    );

    // ...but never to a scoped token, and repos removed from the inventory never reappear.
    let scope_scoped = fx
        .search_ok(
            SCOPED_TOKEN,
            serde_json::json!({"mode": "token", "query": "SCOPE_WORD"}),
        )
        .await;
    assert_eq!(
        scope_scoped["hits"],
        serde_json::json!([]),
        "{scope_scoped}"
    );
    let (denied_status, denied) = fx
        .search(
            SCOPED_TOKEN,
            serde_json::json!({"mode": "token", "query": "SCOPE_WORD", "repos": [SCOPE]}),
        )
        .await;
    assert_eq!(denied_status, axum::http::StatusCode::NOT_FOUND, "{denied}");
    let keep_scoped = fx
        .search_ok(
            SCOPED_TOKEN,
            serde_json::json!({"mode": "token", "query": "KEEP_WORD"}),
        )
        .await;
    assert_eq!(
        keep_scoped["hits"].as_array().unwrap().len(),
        1,
        "{keep_scoped}"
    );
    assert_eq!(keep_scoped["hits"][0]["repo"], KEEP, "{keep_scoped}");
    for word in ["LISTED_WORD", "STALE_WORD"] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                serde_json::json!({"mode": "token", "query": word}),
            )
            .await;
        assert_eq!(r["hits"], serde_json::json!([]), "{word}: {r}");
    }

    // An indexed commit that becomes unreadable is hidden even though its docs remain in the
    // rolled-back directory and the repo is still authorized.
    let gone = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "GONE_WORD", "repos": [GONE]}),
        )
        .await;
    assert_eq!(gone["hits"].as_array().unwrap().len(), 1, "{gone}");
    replace_repo_with_orphan(&fx, GONE, "src/gone.rs", "GONE_REPLACED").await;
    let gone_after = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "GONE_WORD", "repos": [GONE]}),
        )
        .await;
    assert_eq!(gone_after["hits"], serde_json::json!([]), "{gone_after}");
    let replaced = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "GONE_REPLACED", "repos": [GONE]}),
        )
        .await;
    assert_eq!(replaced["hits"], serde_json::json!([]), "{replaced}");
}

#[tokio::test]
async fn admin_search_state_metrics_and_low_disk_pause() {
    let repos: Vec<support::RepoSpec<'_>> = vec![(
        ALPHA,
        &[
            (
                "src/keep.rs",
                b"pub fn keep() { let _ = \"(ALPHA_WORD)\"; }\n",
            ),
            ("bin.dat", b"\0binary ALPHA_WORD"),
        ],
    )];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let mut fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    // Exercise token, words and literal routes so per-mode latency and literal verification
    // metrics are produced.
    for body in [
        serde_json::json!({"mode": "token", "query": "ALPHA_WORD"}),
        serde_json::json!({"mode": "words", "query": "alpha word"}),
        serde_json::json!({"mode": "literal", "query": "(ALPHA_WORD)"}),
    ] {
        let r = fx.search_ok(GOOD_TOKEN, body.clone()).await;
        assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{body}: {r}");
    }

    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["enabled"], true, "{status}");
    assert_eq!(status["indexed_repos"], 1, "{status}");
    assert_eq!(status["lagging_repos"], 0, "{status}");
    assert_eq!(status["queue_depth"], 0, "{status}");
    assert_eq!(status["rollback_available"], false, "{status}");
    assert!(status["last_success_unix"].is_u64(), "{status}");
    assert!(
        status["index_bytes"]["active"].as_u64().unwrap() > 0,
        "{status}"
    );
    assert_eq!(status["excluded"]["binary"], 1, "{status}");

    let (code, metrics) = fx.admin("/metrics").await;
    assert_eq!(code, axum::http::StatusCode::OK);
    for family in [
        "gitfar_search_queue_depth",
        "gitfar_search_publishes_total",
        "gitfar_search_rebuilds_total",
        "gitfar_search_publish_lag_seconds",
        "gitfar_search_last_publish_timestamp_seconds",
        "gitfar_search_index_bytes",
        "gitfar_search_excluded_files",
        "gitfar_search_state",
        "gitfar_search_paused",
        "gitfar_search_requests_total",
        "gitfar_search_duration_seconds",
        "gitfar_search_literal_verified_total",
        "gitfar_search_literal_verification_truncated_total",
    ] {
        assert!(metrics.contains(family), "{family} missing:\n{metrics}");
    }
    assert_eq!(
        metric(&metrics, r#"gitfar_search_state{state="ready"}"#),
        Some(1.0)
    );
    assert_eq!(metric(&metrics, r#"gitfar_search_queue_depth"#), Some(0.0));
    assert_eq!(
        metric(&metrics, r#"gitfar_search_excluded_files{reason="binary"}"#),
        Some(1.0)
    );
    assert_eq!(
        metric(
            &metrics,
            r#"gitfar_search_excluded_files{reason="too_large"}"#
        ),
        Some(0.0)
    );
    assert!(
        metric(
            &metrics,
            r#"gitfar_search_requests_total{mode="token",code="ok"}"#
        )
        .unwrap_or(0.0)
            >= 1.0
    );
    assert!(metrics.contains(r#"gitfar_search_duration_seconds_count{mode="words",code="ok"}"#));
    assert!(
        metric(&metrics, "gitfar_search_literal_verified_total").unwrap_or(0.0) >= 1.0,
        "{metrics}"
    );
    assert!(
        !metrics.contains("ALPHA_WORD") && !metrics.contains("keep.rs"),
        "metric labels must not contain query text or paths: {metrics}"
    );

    // A local head change is reported as lagging with a growing publish lag.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let new_commit = local_commit(
        &fx,
        ALPHA,
        "src/keep.rs",
        b"pub fn keep_new() { let _ = \"NEW_WORD\"; }\n",
    );
    let status = search_status(&fx).await;
    assert_eq!(status["state"], "lagging", "{status}");
    assert_eq!(status["lagging_repos"], 1, "{status}");
    assert!(
        status["publish_lag_seconds"].as_f64().unwrap() > 0.0,
        "{status}"
    );
    let (_, metrics) = fx.admin("/metrics").await;
    assert_eq!(
        metric(&metrics, r#"gitfar_search_state{state="lagging"}"#),
        Some(1.0)
    );
    assert!(metric(&metrics, "gitfar_search_publish_lag_seconds").unwrap() > 0.0);

    // Free disk below disk_min_free pauses index writes/rebuilds and records the reason, while
    // cached readable data, single-repo primitives and readiness keep working.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .disk_min_free("1000TB");
    fx.reload(spec);
    fx.cache.search_index().wait_idle().await;
    let status = search_status(&fx).await;
    assert_eq!(status["state"], "paused", "{status}");
    assert_eq!(status["reason"], "low_disk", "{status}");
    assert_eq!(
        fx.admin_nowait("/readyz").await.0,
        axum::http::StatusCode::OK,
        "paused index writes must not remove readiness"
    );
    let (_, metrics) = fx.admin("/metrics").await;
    assert_eq!(
        metric(&metrics, r#"gitfar_search_state{state="paused"}"#),
        Some(1.0)
    );
    assert_eq!(
        metric(&metrics, r#"gitfar_search_paused{reason="low_disk"}"#),
        Some(1.0)
    );
    // Old cached snapshot remains searchable, and the new commit is not written.
    let old = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "ALPHA_WORD", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(old["hits"].as_array().unwrap().len(), 1, "{old}");
    assert_eq!(old["hits"][0]["resolved_commit"], fx.sha(ALPHA), "{old}");
    assert_eq!(old["diagnostics"]["coverage"], "partial", "{old}");
    let new = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "NEW_WORD", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(new["hits"], serde_json::json!([]), "{new}");
    assert_ne!(new_commit, fx.sha(ALPHA));
    let (read_status, _) = fx
        .read(
            GOOD_TOKEN,
            ALPHA,
            &new_commit,
            "src/keep.rs",
            Some(1),
            Some(1),
        )
        .await;
    assert_eq!(read_status, axum::http::StatusCode::OK);

    // Restoring the floor resumes writes on the next reconcile.
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    fx.reload(spec);
    fx.cache.search_index().wait_idle().await;
    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["reason"], serde_json::Value::Null, "{status}");
    let (_, metrics) = fx.admin("/metrics").await;
    assert_eq!(
        metric(&metrics, r#"gitfar_search_state{state="ready"}"#),
        Some(1.0)
    );
    assert_eq!(
        metric(&metrics, r#"gitfar_search_paused{reason="low_disk"}"#),
        Some(0.0)
    );
    let new = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "NEW_WORD", "repos": [ALPHA]}),
        )
        .await;
    assert_eq!(new["hits"].as_array().unwrap().len(), 1, "{new}");
    assert_eq!(new["hits"][0]["resolved_commit"], new_commit, "{new}");
}

#[tokio::test]
async fn literal_verification_truncation_metric() {
    let data: Vec<Vec<u8>> = (0..81)
        .map(|i| format!("pub fn f{i}() {{ let _ = \"(ALPHA_WORD)\"; }}\n").into_bytes())
        .collect();
    let names: Vec<String> = (0..81).map(|i| format!("src/f{i:02}.rs")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&data)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let repos: Vec<support::RepoSpec<'_>> = vec![(ALPHA, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    let before = fx.admin("/metrics").await.1;
    let verified_before = metric(&before, "gitfar_search_literal_verified_total").unwrap_or(0.0);
    let truncated_before = metric(
        &before,
        "gitfar_search_literal_verification_truncated_total",
    )
    .unwrap_or(0.0);

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "literal", "query": "(ALPHA_WORD)", "k": 8}),
        )
        .await;
    assert_eq!(r["diagnostics"]["route"], "literal", "{r}");
    assert!(
        r["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "literal_verification_pool_truncated"),
        "{r}"
    );
    assert!(!r["hits"].as_array().unwrap().is_empty(), "{r}");
    assert!(
        r["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["snippet"].as_str().unwrap().contains("(ALPHA_WORD)")),
        "{r}"
    );

    let after = fx.admin("/metrics").await.1;
    let verified_after = metric(&after, "gitfar_search_literal_verified_total").unwrap_or(0.0);
    let truncated_after =
        metric(&after, "gitfar_search_literal_verification_truncated_total").unwrap_or(0.0);
    assert!(
        verified_after - verified_before >= 80.0,
        "verified delta {}",
        verified_after - verified_before
    );
    assert!(
        truncated_after - truncated_before >= 1.0,
        "truncated delta {}",
        truncated_after - truncated_before
    );
}

#[tokio::test]
async fn failed_rebuild_keeps_old_directory_and_serves_old_snapshot() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let repos: Vec<support::RepoSpec<'_>> = vec![
        (
            ALPHA,
            &[("src/a.rs", b"const A: &str = \"ALPHA_OLD_WORD\";\n")],
        ),
        (
            BETA,
            &[("src/b.rs", b"const B: &str = \"BETA_OLD_WORD\";\n")],
        ),
    ];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA]).search_repos(Some(&[ALPHA, BETA]));
    let mut fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;
    let old_beta_sha = fx.sha(BETA).to_owned();
    let initial = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "BETA_OLD_WORD", "repos": [BETA]}),
        )
        .await;
    assert_eq!(initial["hits"].as_array().unwrap().len(), 1, "{initial}");

    // Move BETA to a new commit whose blob is loose and unreadable, so the replacement build
    // fails while the old snapshot and directory are still valid.
    let bare = fx.cache.path(BETA);
    support::git(&bare, &["config", "fetch.unpackLimit", "100000"]);
    let new_beta_sha = fx.commit_push(
        BETA,
        &[("src/b.rs", Some(b"const B: &str = \"BETA_NEW_WORD\";\n"))],
        "newer",
    );
    let remote = format!("file://{}", fx.upstream(BETA).display());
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
    support::git(&bare, &["update-ref", "refs/heads/trunk", &new_beta_sha]);
    support::git(&bare, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
    let blob = support::git(&bare, &["rev-parse", &format!("{new_beta_sha}:src/b.rs")])
        .trim()
        .to_owned();
    let blob_path = bare.join("objects").join(&blob[..2]).join(&blob[2..]);
    assert!(
        blob_path.exists(),
        "expected loose blob {}",
        blob_path.display()
    );
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o000)).unwrap();

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_rules(cache_dir, ALPHA, "words-old"))
        .await;
    let generation_before = link_generation(&fx.cache_dir);
    assert_no_manifest(&fx.cache_dir);

    fx.cache.refresh(BETA, None).await;
    fx.cache.search_index().wait_idle().await;
    fx.cache.refresh(ALPHA, None).await;
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;

    // The failure left the active directory and snapshot untouched.
    assert_eq!(link_generation(&fx.cache_dir), generation_before);
    assert_eq!(
        complete_generations(&fx.cache_dir),
        vec![generation_before.clone()]
    );
    assert_eq!(
        generation_entries(&fx.cache_dir),
        vec![generation_before.clone()],
        "a failed rebuild must leave no build directory behind"
    );
    let status = search_status(&fx).await;
    assert_eq!(status["generation"], generation_before, "{status}");
    assert_eq!(status["rollback_available"], false, "{status}");
    assert_eq!(status["state"], "lagging", "{status}");
    assert_no_manifest(&fx.cache_dir);

    let old = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "BETA_OLD_WORD", "repos": [BETA]}),
        )
        .await;
    assert_eq!(old["hits"].as_array().unwrap().len(), 1, "{old}");
    assert_eq!(old["hits"][0]["resolved_commit"], old_beta_sha, "{old}");
    assert_eq!(old["diagnostics"]["coverage"], "partial", "{old}");
    let (read_status, read) = fx
        .read(
            GOOD_TOKEN,
            BETA,
            &old_beta_sha,
            "src/b.rs",
            Some(1),
            Some(1),
        )
        .await;
    assert_eq!(read_status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(BETA, &old_beta_sha, "src/b.rs")
    );

    // Recovery publishes a new generation and retains the old one for rollback.
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o644)).unwrap();
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let status = search_status(&fx).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["rollback_available"], true, "{status}");
    let new_generation = link_generation(&fx.cache_dir);
    assert_ne!(new_generation, generation_before);
    assert_eq!(
        complete_generations(&fx.cache_dir),
        vec![generation_before.clone(), new_generation]
    );
    assert_eq!(
        generation_entries(&fx.cache_dir).len(),
        2,
        "no build directory may remain after a successful switch"
    );
    assert_no_manifest(&fx.cache_dir);
    let new = fx
        .search_ok(
            GOOD_TOKEN,
            serde_json::json!({"mode": "token", "query": "BETA_NEW_WORD", "repos": [BETA]}),
        )
        .await;
    assert_eq!(new["hits"].as_array().unwrap().len(), 1, "{new}");
    assert_eq!(new["hits"][0]["resolved_commit"], new_beta_sha, "{new}");
    let (read_status, read) = fx
        .read(
            GOOD_TOKEN,
            BETA,
            &old_beta_sha,
            "src/b.rs",
            Some(1),
            Some(1),
        )
        .await;
    assert_eq!(read_status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(
        read_text_lines(&read),
        fx.upstream_lines(BETA, &old_beta_sha, "src/b.rs")
    );
}

#[tokio::test]
async fn retained_rollback_and_building_bytes_count_toward_budget() {
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"BETA_WORD\";\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA, BETA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_rules(cache_dir, ALPHA, "words-old"))
        .await;
    tokio::join!(fx.cache.refresh(ALPHA, None), fx.cache.refresh(BETA, None));
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;

    let status = search_status(&fx).await;
    assert_no_manifest(&fx.cache_dir);
    let active = status["index_bytes"]["active"].as_u64().unwrap();
    let rollback = status["index_bytes"]["rollback"].as_u64().unwrap();
    let total = status["index_bytes"]["total"].as_u64().unwrap();
    assert!(active > 0 && rollback > 0, "{status}");
    assert!(
        total >= active + rollback,
        "active and rollback must be disjoint, total={total}: {status}"
    );
    let on_disk = index_bytes(&fx.cache_dir);
    assert_eq!(
        total, on_disk,
        "total index usage must match every persistent index directory once"
    );

    // Budget that fits repos plus only the active generation still counts the retained rollback
    // and evicts the non-warm repo.
    let repo_a = dir_size(&fx.cache.path(ALPHA));
    let repo_b = dir_size(&fx.cache.path(BETA));
    let used = disk_used(&fx).await;
    assert_eq!(
        used,
        repo_a + repo_b + total,
        "disk used must include active + rollback generations once"
    );
    let budget = repo_a + repo_b + active;
    assert!(
        budget > repo_a + repo_b && total > active,
        "test budget must depend on the retained rollback bytes"
    );
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA, BETA]))
        .disk_budget(&format!("{budget}B"));
    let mut fx = fx;
    fx.reload(spec);
    fx.cache.tick(12 * 60).await;
    fx.cache.search_index().wait_idle().await;
    assert!(fx.cache.path(ALPHA).exists(), "warm_list repo stays");
    assert!(
        !fx.cache.path(BETA).exists(),
        "rollback generation bytes must count toward disk_budget"
    );
}

#[tokio::test]
async fn index_usage_and_rollback_derive_from_link_and_directories() {
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")]),
        (BETA, &[("src/b.rs", b"const B: &str = \"BETA_WORD\";\n")]),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA, BETA]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    fx.warm(GOOD_TOKEN, BETA).await;

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_rules(cache_dir, ALPHA, "words-old"))
        .await;
    tokio::join!(fx.cache.refresh(ALPHA, None), fx.cache.refresh(BETA, None));
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;

    // Drop any legacy manifest so only the active link and generation directories remain; status
    // and rollback availability must still come from the filesystem.
    let _ = std::fs::remove_file(fx.cache_dir.join("search.manifest.json"));
    let current = link_generation(&fx.cache_dir);
    let filesystem_generations = complete_generations(&fx.cache_dir);
    assert_eq!(filesystem_generations.len(), 2);
    let rollback = filesystem_generations
        .iter()
        .find(|g| *g != &current)
        .expect("retained rollback generation")
        .clone();
    let active_size = dir_size(&fx.cache_dir.join("search.generations").join(&current));
    let rollback_size = dir_size(&fx.cache_dir.join("search.generations").join(&rollback));

    let status = search_status(&fx).await;
    assert_eq!(status["generation"], current.as_str(), "{status}");
    assert_eq!(status["rollback_available"], true, "{status}");
    assert_eq!(status["index_bytes"]["active"], active_size, "{status}");
    assert_eq!(status["index_bytes"]["rollback"], rollback_size, "{status}");
    assert_eq!(
        status["index_bytes"]["building"], 0,
        "no build directory exists after a completed switch: {status}"
    );
    assert_eq!(
        status["index_bytes"]["total"],
        active_size + rollback_size,
        "{status}"
    );
    assert_eq!(
        status["index_bytes"]["total"],
        index_bytes(&fx.cache_dir),
        "{status}"
    );
    assert_no_manifest(&fx.cache_dir);
}

#[test]
fn search_resource_limits_validate_and_keep_restart_only_keys() {
    use gitfard::config::{Config, ConfigHandle};

    let base = "[server]\nlisten = \"127.0.0.1:0\"\ncache_dir = \"/tmp/gitfar-test\"\n\
                [cache]\ndisk_budget = \"1GB\"\n[search]\n";
    for bad in [
        "index_threads = 0",
        "index_threads = 2\nwriter_memory = \"20MB\"",
        "queue_limit = 0",
    ] {
        let err = Config::from_toml_str(&format!("{base}{bad}")).unwrap_err();
        assert!(err.to_string().contains("search."), "{bad}: {err}");
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gitfard.toml");
    std::fs::write(
        &path,
        format!("{base}index_threads = 2\nwriter_memory = \"40MB\"\nqueue_limit = 8\n"),
    )
    .unwrap();
    let handle = ConfigHandle::load(&path).unwrap();
    let cfg = handle.current();
    assert_eq!(cfg.search.index_threads, 2);
    assert_eq!(cfg.search.writer_memory, 40_000_000);
    assert_eq!(cfg.search.queue_limit, 8);
    drop(cfg);

    std::fs::write(
        &path,
        format!("{base}index_threads = 3\nwriter_memory = \"80MB\"\nqueue_limit = 16\n"),
    )
    .unwrap();
    handle.reload().unwrap();
    let cfg = handle.current();
    assert_eq!(cfg.search.index_threads, 2, "restart-only");
    assert_eq!(cfg.search.writer_memory, 40_000_000, "restart-only");
    assert_eq!(cfg.search.queue_limit, 16, "live reload");
}

#[tokio::test]
async fn background_queue_depth_is_bounded_and_coalesces() {
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(ALPHA, &[("src/a.rs", b"const A: &str = \"ALPHA_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA])
        .search_repos(Some(&[ALPHA]))
        .search_extra("queue_limit = 3");
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;

    // Hold the repo write lock so the worker starts but blocks before draining the queue.
    let hold = fx.cache.lock(ALPHA).write_owned().await;
    fx.cache.schedule_search_repo(ALPHA);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = search_status(&fx).await;
        // `running` is set at enqueue time; wait until the worker has dequeued ALPHA and is
        // blocked on the repo lock so later schedules land in the pending queue.
        if status["running"] == true && status["queue_depth"] == 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    // Duplicate repo tasks collapse into one pending entry.
    for _ in 0..20 {
        fx.cache.schedule_search_repo(BETA);
    }
    let status = search_status(&fx).await;
    assert_eq!(status["queue_depth"], 1, "{status}");
    assert_eq!(status["running"], true, "{status}");

    // More distinct repos than the limit coalesce into one full reconciliation.
    for i in 0..10 {
        fx.cache
            .schedule_search_repo(&format!("example.com/acme/q{i}"));
    }
    let status = search_status(&fx).await;
    assert!(
        status["queue_depth"].as_u64().unwrap() <= 3,
        "queue depth must stay bounded by queue_limit: {status}"
    );
    let (_, metrics) = fx.admin_nowait("/metrics").await;
    let depth = metric(&metrics, "gitfar_search_queue_depth").unwrap();
    assert!((1.0..=3.0).contains(&depth), "depth={depth}");

    drop(hold);
    fx.cache.search_index().wait_idle().await;
    let status = search_status(&fx).await;
    assert_eq!(status["queue_depth"], 0, "{status}");
    assert_eq!(status["running"], false, "{status}");
}

// ---- temporary-instance restart / low-disk / rollback drill (TDD: no, ops drill) ----

fn find_git() -> std::path::PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    std::path::PathBuf::from("/usr/bin/git")
}

fn make_repo(work: &Path, files: &[(&str, &[u8])]) -> String {
    std::fs::create_dir_all(work).unwrap();
    support::git(work, &["init", "-q", "-b", "trunk"]);
    for (path, data) in files {
        let full = work.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, data).unwrap();
    }
    support::git(work, &["add", "-A"]);
    support::git(
        work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    support::git(work, &["rev-parse", "HEAD"]).trim().to_owned()
}

fn sha256_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

#[allow(clippy::too_many_arguments)]
fn write_drill_config(
    path: &Path,
    cache_dir: &Path,
    upstream_dir: &Path,
    search_repos: &[&str],
    disk_min_free: &str,
) {
    let git = find_git();
    let wrapper_dir = path.parent().unwrap().join("bin");
    std::fs::create_dir_all(&wrapper_dir).unwrap();
    let wrapper = wrapper_dir.join("git");
    let base = format!("file://{}/", upstream_dir.display());
    let script = format!(
        "#!/bin/sh\nGIT_ALLOW_PROTOCOL=file exec '{}' -c 'url.{}.insteadOf=https://' \"$@\"\n",
        git.display(),
        base
    );
    std::fs::write(&wrapper, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let list = |xs: &[&str]| {
        xs.iter()
            .map(|x| format!("{x:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let config = format!(
        "allowlist = [\"example.com/acme\"]\n\
         warm_list = [{warm}]\n\
         [server]\nlisten = \"127.0.0.1:0\"\nadmin_listen = \"127.0.0.1:0\"\n\
         cache_dir = {cache:?}\nlog_format = \"json\"\n\
         [cache]\ndisk_budget = \"1GB\"\ndisk_min_free = {min_free:?}\nbranch_ttl = \"60s\"\n\
         [search]\nrepos = [{repos}]\nindex_threads = 1\nwriter_memory = \"50MB\"\nqueue_limit = 16\n\
         [[client_tokens]]\nid = \"drill\"\nhash = {good:?}\n\
         [[client_tokens]]\nid = \"scoped\"\nhash = {scoped:?}\nscope = [{alpha:?}]\n",
        warm = list(&["example.com/acme/alpha", "example.com/acme/beta"]),
        cache = cache_dir,
        min_free = disk_min_free,
        repos = list(search_repos),
        good = sha256_hash(GOOD_TOKEN),
        scoped = sha256_hash(SCOPED_TOKEN),
        alpha = "example.com/acme/alpha",
    );
    std::fs::write(path, config).unwrap();
}

struct DrillService {
    child: std::process::Child,
    api: String,
    admin: String,
    logs: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl DrillService {
    fn start(config: &Path) -> DrillService {
        let wrapper_dir = config.parent().unwrap().join("bin");
        let path_env = format!(
            "{}:{}",
            wrapper_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_gitfard"))
            .args(["serve", "--config", config.to_str().unwrap()])
            .env("PATH", path_env)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logs_thread = logs.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                logs_thread.lock().unwrap().push(line);
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let (mut api, mut admin) = (None, None);
        while api.is_none() || admin.is_none() {
            {
                let guard = logs.lock().unwrap();
                for line in guard.iter() {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let msg = v["fields"]["message"].as_str().unwrap_or("");
                    if msg == "API listening" {
                        api = v["fields"]["listen"].as_str().map(str::to_owned);
                    } else if msg == "admin listening" {
                        admin = v["fields"]["admin_listen"].as_str().map(str::to_owned);
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "service did not log listeners: {:?}",
                logs.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        DrillService {
            child,
            api: api.unwrap(),
            admin: admin.unwrap(),
            logs,
        }
    }

    fn stop(mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(std::time::Instant::now() < deadline, "service did not stop");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn hup(&self) {
        let status = std::process::Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (u16, String) {
        use std::io::{Read, Write};
        let addr = if path.starts_with("/v1") || path.starts_with("/v2") {
            &self.api
        } else {
            &self.admin
        };
        let body_text = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(t) = token {
            req += &format!("Authorization: Bearer {t}\r\n");
        }
        if !body_text.is_empty() {
            req += &format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body_text.len()
            );
        }
        req += "\r\n";
        req += &body_text;
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, body.to_owned())
    }

    fn json(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let (status, text) = self.request(method, path, token, body);
        (
            status,
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
        )
    }

    fn wait_search(
        &self,
        what: &str,
        check: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let (status, text) = self.request("GET", "/status", None, None);
            if status == 200 {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if check(&v["search"]) {
                        return v["search"].clone();
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; last status: {text}; logs: {:?}",
                self.logs.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn metric(&self, series: &str) -> Option<f64> {
        let (_, text) = self.request("GET", "/metrics", None, None);
        metric(&text, series)
    }
}

fn update_drill_config_search_repos(
    config: &Path,
    cache_dir: &Path,
    upstream_dir: &Path,
    repos: &[&str],
) {
    write_drill_config(config, cache_dir, upstream_dir, repos, "0B");
}

#[test]
#[ignore]
fn operations_drill_restart_low_disk_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let up = tmp.path().join("up");
    let work = tmp.path().join("work");
    let alpha = "example.com/acme/alpha";
    let beta = "example.com/acme/beta";
    for (url, file, word) in [
        (alpha, "src/alpha.rs", "DRILL_ALPHA_WORD"),
        (beta, "src/beta.rs", "DRILL_BETA_WORD"),
    ] {
        let w = work.join(url);
        make_repo(
            &w,
            &[(
                file,
                format!("pub fn drill() {{ let _ = \"{word}\"; }}\n").as_bytes(),
            )],
        );
        let bare = up.join(format!("{url}.git"));
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        support::git(&w, &["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
    }
    let cache_dir = tmp.path().join("cache");
    let config = tmp.path().join("gitfard.toml");
    write_drill_config(&config, &cache_dir, &up, &[alpha, beta], "0B");

    let mut peak_used = 0u64;
    let mut peak_index = 0u64;
    let mut peak_building = 0u64;
    let observe =
        |svc: &DrillService, peak_used: &mut u64, peak_index: &mut u64, peak_building: &mut u64| {
            let (status, text) = svc.request("GET", "/status", None, None);
            if status == 200 {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    *peak_used = (*peak_used).max(v["disk"]["used"].as_u64().unwrap_or(0));
                    let ib = &v["search"]["index_bytes"];
                    let total = ib["active"].as_u64().unwrap_or(0)
                        + ib["building"].as_u64().unwrap_or(0)
                        + ib["rollback"].as_u64().unwrap_or(0);
                    *peak_index = (*peak_index).max(total);
                    *peak_building = (*peak_building).max(ib["building"].as_u64().unwrap_or(0));
                }
            }
        };

    let svc = DrillService::start(&config);
    let status = svc.wait_search("initial ready", |s| {
        s["state"] == "ready" && s["indexed_repos"] == 2
    });
    assert_eq!(status["rollback_available"], false, "{status}");
    let generation_initial = status["generation"].as_str().unwrap().to_owned();
    assert_no_manifest(&cache_dir);
    observe(&svc, &mut peak_used, &mut peak_index, &mut peak_building);

    // Actual HTTP search / read-back / grep before any operations.
    let (code, hits) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{hits}");
    let hit = &hits["hits"][0];
    let sha = hit["resolved_commit"].as_str().unwrap();
    let (code, read) = svc.json(
        "POST",
        "/v1/read",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"repo": alpha, "rev": sha, "path": "src/alpha.rs"})),
    );
    assert_eq!(code, 200, "{read}");
    assert!(read["text"].as_str().unwrap().contains("DRILL_ALPHA_WORD"));
    let (code, grep) = svc.json(
        "POST",
        "/v1/grep",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"repo": alpha, "pattern": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{grep}");
    assert!(
        grep["text"].as_str().unwrap().contains("DRILL_ALPHA_WORD"),
        "{grep}"
    );

    // Simulated low disk: disk_min_free above any real free space.
    write_drill_config(&config, &cache_dir, &up, &[alpha, beta], "1000TB");
    svc.hup();
    let paused = svc.wait_search("paused", |s| {
        s["state"] == "paused" && s["reason"] == "low_disk"
    });
    assert_eq!(paused["state"], "paused", "{paused}");
    assert_eq!(svc.request("GET", "/readyz", None, None).0, 200);
    assert_eq!(
        svc.metric(r#"gitfar_search_paused{reason="low_disk"}"#),
        Some(1.0)
    );
    let (code, cached) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{cached}");
    assert_eq!(cached["hits"].as_array().unwrap().len(), 1, "{cached}");
    assert!(
        svc.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("search index writes paused") && l.contains("low_disk")),
        "pause reason must be logged"
    );

    // Restore the floor via SIGHUP.
    write_drill_config(&config, &cache_dir, &up, &[alpha, beta], "0B");
    svc.hup();
    svc.wait_search("recovered ready", |s| s["state"] == "ready");
    observe(&svc, &mut peak_used, &mut peak_index, &mut peak_building);
    svc.stop();

    // Restart over the persisted cache: the last switched generation is served again.
    let svc = DrillService::start(&config);
    let restarted = svc.wait_search("restart ready", |s| {
        s["state"] == "ready" && s["indexed_repos"] == 2
    });
    assert_eq!(restarted["generation"], generation_initial, "{restarted}");
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_BETA_WORD"})),
    );
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["hits"][0]["repo"], beta, "{r}");
    svc.stop();

    // Force a rule-incompatible rebuild into a new generation, retaining the previous one. Poison
    // beta, which is removed from the current inventory before the rollback drill.
    poison_rules(&cache_dir, beta, "words-old");
    let svc = DrillService::start(&config);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let rebuilt = loop {
        let (_, text) = svc.request("GET", "/status", None, None);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let s = &v["search"];
        let ib = &s["index_bytes"];
        peak_used = peak_used.max(v["disk"]["used"].as_u64().unwrap_or(0));
        peak_index = peak_index.max(
            ib["active"].as_u64().unwrap_or(0)
                + ib["building"].as_u64().unwrap_or(0)
                + ib["rollback"].as_u64().unwrap_or(0),
        );
        peak_building = peak_building.max(ib["building"].as_u64().unwrap_or(0));
        if s["state"] == "ready"
            && s["rollback_available"] == true
            && s["generation"].as_str() != Some(generation_initial.as_str())
        {
            break s.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rebuild did not finish: {v}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(
        svc.metric(r#"gitfar_search_rebuilds_total{result="ok"}"#)
            .unwrap_or(0.0)
            >= 1.0
    );
    let new_generation = rebuilt["generation"].as_str().unwrap().to_owned();
    assert_no_manifest(&cache_dir);
    let previous_generation = complete_generations(&cache_dir)
        .into_iter()
        .find(|g| g != &new_generation)
        .expect("retained rollback generation");
    assert_eq!(previous_generation, generation_initial);
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");

    // Tighten the inventory (remove beta) while the new generation is active, then roll back.
    update_drill_config_search_repos(&config, &cache_dir, &up, &[alpha]);
    svc.hup();
    svc.wait_search("inventory tightened", |s| {
        s["state"] == "ready" && s["indexed_repos"] == 1
    });
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_BETA_WORD"})),
    );
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["hits"], serde_json::json!([]), "{r}");
    svc.stop();

    let link = cache_dir.join("search");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(format!("search.generations/{previous_generation}"), &link).unwrap();
    let svc = DrillService::start(&config);
    let rolled = svc.wait_search("rolled back ready", |s| {
        s["state"] == "ready" && s["generation"] == previous_generation.as_str()
    });
    assert_eq!(rolled["rollback_available"], true, "{rolled}");
    assert_ne!(rolled["generation"], new_generation, "{rolled}");
    assert_eq!(
        complete_generations(&cache_dir),
        vec![previous_generation.clone(), new_generation.clone()]
    );
    assert_no_manifest(&cache_dir);
    // The retained directory contains beta documents, but current inventory scope hides them.
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_BETA_WORD"})),
    );
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["hits"], serde_json::json!([]), "{r}");
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["hits"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["hits"][0]["repo"], alpha, "{r}");

    // Disabling search keeps the six single-repo primitives working.
    update_drill_config_search_repos(&config, &cache_dir, &up, &[]);
    svc.hup();
    svc.wait_search("disabled", |s| s["state"] == "disabled");
    let (code, r) = svc.json(
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"mode": "token", "query": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 404, "{r}");
    let (code, listing) = svc.json(
        "POST",
        "/v1/list",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"repo": alpha})),
    );
    assert_eq!(code, 200, "{listing}");
    let (code, read) = svc.json(
        "POST",
        "/v1/read",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"repo": alpha, "path": "src/alpha.rs"})),
    );
    assert_eq!(code, 200, "{read}");
    let (code, grep) = svc.json(
        "POST",
        "/v1/grep",
        Some(GOOD_TOKEN),
        Some(serde_json::json!({"repo": alpha, "pattern": "DRILL_ALPHA_WORD"})),
    );
    assert_eq!(code, 200, "{grep}");
    assert!(grep["text"].as_str().unwrap().contains("DRILL_ALPHA_WORD"));
    svc.stop();

    println!(
        "drill peak disk_used_bytes={peak_used} index_bytes={peak_index} building_bytes={peak_building} generations={generation_initial}->{new_generation} rollback={previous_generation}"
    );
}

#[tokio::test]
async fn disabled_search_reports_disabled_state() {
    let repos: Vec<support::RepoSpec<'_>> =
        vec![(ALPHA, &[("src/keep.rs", b"const A: &str = \"A_WORD\";\n")])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]);
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let status = search_status(&fx).await;
    assert_eq!(status["state"], "disabled", "{status}");
    assert_eq!(status["enabled"], false, "{status}");
    let (_, metrics) = fx.admin("/metrics").await;
    assert_eq!(
        metric(&metrics, r#"gitfar_search_state{state="disabled"}"#),
        Some(1.0)
    );
    assert_eq!(fx.admin("/readyz").await.0, axum::http::StatusCode::OK);
}
