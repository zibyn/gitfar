//! Reusable HTTP fixture: local bare upstreams over `file://`, a live `RepoCache`, and
//! request helpers for the single-repo primitives and `POST /v2/search_code`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitfard::cache::RepoCache;
use gitfard::config::ConfigHandle;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

pub const GOOD_TOKEN: &str = "gfr_good";
pub const SCOPED_TOKEN: &str = "gfr_old";

/// Opens a Tantivy index writer, retrying briefly if a sibling test's child process is
/// momentarily holding an inherited writer-lock file descriptor.
pub fn open_index_writer(index: &tantivy::Index, memory: usize) -> tantivy::IndexWriter {
    let mut attempts = 0;
    loop {
        match index.writer(memory) {
            Ok(writer) => return writer,
            Err(tantivy::TantivyError::LockFailure(..)) if attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => panic!("open index writer: {e}"),
        }
    }
}

/// Complete `gen-*` directories, ordered by generation number.
pub fn complete_generations(cache_dir: &Path) -> Vec<String> {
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

/// The generation directory name the active `search` link points at.
pub fn link_generation(cache_dir: &Path) -> String {
    std::fs::read_link(cache_dir.join("search"))
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// One `[[client_tokens]]` entry: the raw token is used by requests, the hash is configured.
#[derive(Clone)]
pub struct TokenSpec {
    pub id: &'static str,
    pub token: &'static str,
    pub hash: String,
    pub scope: Option<Vec<String>>,
}

impl TokenSpec {
    pub fn new(id: &'static str, token: &'static str, scope: Option<&[&str]>) -> Self {
        use sha2::{Digest, Sha256};
        let hash = format!("sha256:{}", hex::encode(Sha256::digest(token.as_bytes())));
        TokenSpec {
            id,
            token,
            hash,
            scope: scope.map(|s| s.iter().map(|x| x.to_string()).collect()),
        }
    }

    pub fn global() -> Self {
        TokenSpec::new("all", GOOD_TOKEN, None)
    }

    pub fn scoped(id: &'static str, scope: &[&str]) -> Self {
        TokenSpec::new(id, SCOPED_TOKEN, Some(scope))
    }
}

/// Config inputs that vary between tests. `search_repos: None` omits `[search]` entirely;
/// `Some(vec![])` writes an empty `[search].repos`.
#[derive(Clone)]
pub struct ConfigSpec {
    pub allowlist: Vec<String>,
    pub denylist: Vec<String>,
    pub warm_list: Vec<String>,
    pub search_repos: Option<Vec<String>>,
    pub glossary: BTreeMap<String, Vec<String>>,
    pub tokens: Vec<TokenSpec>,
    pub extra: String,
    pub disk_budget: String,
    pub disk_min_free: String,
    pub search_extra: String,
}

impl ConfigSpec {
    pub fn new(allowlist: &[&str], warm_list: &[&str]) -> Self {
        ConfigSpec {
            allowlist: allowlist.iter().map(|s| s.to_string()).collect(),
            denylist: Vec::new(),
            warm_list: warm_list.iter().map(|s| s.to_string()).collect(),
            search_repos: None,
            glossary: BTreeMap::new(),
            tokens: vec![TokenSpec::global()],
            extra: String::new(),
            disk_budget: "1GB".to_owned(),
            disk_min_free: "0B".to_owned(),
            search_extra: String::new(),
        }
    }

    pub fn disk_budget(mut self, value: &str) -> Self {
        self.disk_budget = value.to_owned();
        self
    }

    pub fn disk_min_free(mut self, value: &str) -> Self {
        self.disk_min_free = value.to_owned();
        self
    }

    /// Extra `[search]` keys, written after `repos` (e.g. `index_threads = 1`).
    pub fn search_extra(mut self, extra: &str) -> Self {
        self.search_extra = extra.to_owned();
        self
    }

    pub fn search_repos(mut self, repos: Option<&[&str]>) -> Self {
        self.search_repos = repos.map(|r| r.iter().map(|s| s.to_string()).collect());
        self
    }

    pub fn glossary(mut self, entries: &[(&str, &[&str])]) -> Self {
        self.glossary = entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect();
        self
    }

    pub fn tokens(mut self, tokens: Vec<TokenSpec>) -> Self {
        self.tokens = tokens;
        self
    }

    pub fn extra(mut self, extra: &str) -> Self {
        self.extra = extra.to_string();
        self
    }
}

/// One file in a fixture work tree: repository-relative path and contents.
pub type FileSpec<'a> = (&'a str, &'a [u8]);
/// The file list of one fixture repository.
pub type FileSet<'a> = &'a [FileSpec<'a>];
/// One fixture repository: canonical URL and its files.
pub type RepoSpec<'a> = (&'a str, FileSet<'a>);
/// The repositories passed to [`Fixture::new`].
pub type Repos<'a> = &'a [RepoSpec<'a>];

pub struct Fixture {
    pub tmp: TempDir,
    pub cache_dir: PathBuf,
    pub config_path: PathBuf,
    pub config: Arc<ConfigHandle>,
    pub cache: Arc<RepoCache>,
    pub repos: BTreeMap<String, PathBuf>,
    pub shas: BTreeMap<String, String>,
    spec: ConfigSpec,
    git_bin: PathBuf,
}

impl Fixture {
    /// Creates one local work tree + bare upstream per `(canonical URL, files)` and a running
    /// service over those upstreams.
    pub fn new(repos: Repos<'_>, spec: ConfigSpec) -> Fixture {
        Fixture::build(repos, spec, Path::new("git"))
    }

    /// Like [`Fixture::new`] but uses `git_bin` for every clone/fetch (e.g. a logging wrapper).
    pub fn new_with_git(repos: Repos<'_>, spec: ConfigSpec, git_bin: &Path) -> Fixture {
        Fixture::build(repos, spec, git_bin)
    }

    fn build(repos: Repos<'_>, spec: ConfigSpec, git_bin: &Path) -> Fixture {
        let tmp = TempDir::new().unwrap();
        let mut work_dirs = BTreeMap::new();
        let mut shas = BTreeMap::new();
        for (url, files) in repos {
            let work = tmp.path().join("work").join(url);
            std::fs::create_dir_all(&work).unwrap();
            git(&work, &["init", "-q", "-b", "trunk"]);
            for (path, data) in *files {
                write_file(&work, path, data);
            }
            git(&work, &["add", "-A"]);
            let sha = commit(&work, "init");
            let upstream = tmp.path().join("up").join(format!("{url}.git"));
            std::fs::create_dir_all(upstream.parent().unwrap()).unwrap();
            git(
                &work,
                &["clone", "-q", "--bare", ".", upstream.to_str().unwrap()],
            );
            work_dirs.insert(url.to_string(), work);
            shas.insert(url.to_string(), sha);
        }
        let cache_dir = tmp.path().join("cache");
        let config_path = tmp.path().join("gitfard.toml");
        let src = render_config(&cache_dir, &spec);
        std::fs::write(&config_path, src).unwrap();
        let config = Arc::new(ConfigHandle::load(&config_path).unwrap());
        let base = format!("file://{}/up/", tmp.path().display());
        let cache = Arc::new(
            RepoCache::open(config.clone())
                .unwrap()
                .with_upstream(&base, git_bin),
        );
        Fixture {
            tmp,
            cache_dir,
            config_path,
            config,
            cache,
            repos: work_dirs,
            shas,
            spec,
            git_bin: git_bin.to_path_buf(),
        }
    }

    pub fn sha(&self, repo: &str) -> &str {
        &self.shas[repo]
    }

    pub fn work(&self, repo: &str) -> &Path {
        &self.repos[repo]
    }

    pub fn upstream(&self, repo: &str) -> PathBuf {
        self.tmp.path().join("up").join(format!("{repo}.git"))
    }

    /// Drops the current `RepoCache` and opens a fresh one over the same cache directory and
    /// persisted search index, waiting briefly for background tasks to release the dir lock.
    pub async fn reopen_cache(self) -> Fixture {
        self.reopen_cache_after(|_| {}).await
    }

    /// Like [`Fixture::reopen_cache`], but runs `mutate` on the cache directory while the old
    /// cache and its search writer are closed (used to inspect or alter persisted index state).
    pub async fn reopen_cache_after(self, mutate: impl FnOnce(&Path)) -> Fixture {
        let base = format!("file://{}/up/", self.tmp.path().display());
        let Fixture {
            tmp,
            cache_dir,
            config_path,
            config,
            cache,
            repos,
            shas,
            spec,
            git_bin,
        } = self;
        drop(cache);
        mutate(&cache_dir);
        for _ in 0..500 {
            if let Ok(cache) = RepoCache::open(config.clone()) {
                return Fixture {
                    tmp,
                    cache_dir,
                    config_path,
                    config,
                    cache: Arc::new(cache.with_upstream(&base, &git_bin)),
                    repos,
                    shas,
                    spec,
                    git_bin,
                };
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("cache dir stayed locked after dropping the old cache");
    }

    /// Rewrites the config file and SIGHUP-reloads it, triggering the background reconcile
    /// the server performs after a successful reload.
    pub fn reload(&mut self, spec: ConfigSpec) {
        std::fs::write(&self.config_path, render_config(&self.cache_dir, &spec)).unwrap();
        self.config.reload().unwrap();
        self.spec = spec;
        self.cache.schedule_search_reconcile();
    }

    pub fn spec(&self) -> &ConfigSpec {
        &self.spec
    }

    /// Writes, removes or rewrites files in the work tree, commits, and pushes to the bare upstream.
    pub fn commit_push(
        &mut self,
        repo: &str,
        files: &[(&str, Option<&[u8]>)],
        msg: &str,
    ) -> String {
        let work = self.repos[repo].clone();
        for (path, data) in files {
            let full = work.join(path);
            match data {
                Some(data) => write_file(&work, path, data),
                None => {
                    std::fs::remove_file(&full).unwrap();
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
            }
        }
        git(&work, &["add", "-A"]);
        let sha = commit(&work, msg);
        let branch = git(&work, &["symbolic-ref", "--short", "HEAD"])
            .trim()
            .to_owned();
        let upstream = self.upstream(repo);
        git(
            &work,
            &[
                "push",
                "-q",
                upstream.to_str().unwrap(),
                &format!("HEAD:refs/heads/{branch}"),
            ],
        );
        self.shas.insert(repo.to_string(), sha.clone());
        sha
    }

    /// Lines of `rev:path` from the local upstream, retaining their newlines.
    pub fn upstream_lines(&self, repo: &str, rev: &str, path: &str) -> Vec<String> {
        let out = git(&self.upstream(repo), &["show", &format!("{rev}:{path}")]);
        out.split_inclusive('\n').map(str::to_owned).collect()
    }

    /// Generic HTTP request; `token` is the raw bearer token.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        // Fixture requests wait for already queued background publication so tests can observe
        // settled search state without racing the single writer. The server's real queries do not
        // wait; they observe whatever was published at that instant.
        self.cache.search_index().wait_idle().await;
        let (status, value) = self.request_nowait(method, path, token, body).await;
        if path != "/v2/search_code" {
            // Requests such as /v1/list and /v1/read may have triggered a refresh, enqueueing
            // publication; settle it before returning to the test.
            self.cache.search_index().wait_idle().await;
        }
        (status, value)
    }

    /// [`Fixture::request`] without waiting for background publication before or after; used to
    /// observe requests while a rebuild is in progress.
    pub async fn request_nowait(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let req = req.body(body).unwrap();
        let resp = gitfard::http::router(self.config.clone(), self.cache.clone())
            .oneshot(req)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, value)
    }

    /// Admin GET without waiting on background search work.
    pub async fn admin_nowait(&self, path: &str) -> (StatusCode, String) {
        let resp = gitfard::admin::router(self.config.clone(), self.cache.clone())
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    pub async fn call(&self, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.request("POST", path, Some(token), Some(body)).await
    }

    pub async fn search(&self, token: &str, body: Value) -> (StatusCode, Value) {
        self.call(token, "/v2/search_code", body).await
    }

    pub async fn search_ok(&self, token: &str, body: Value) -> Value {
        let (status, r) = self.search(token, body).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        r
    }

    /// Warms a repo through an existing single-repo request.
    pub async fn warm(&self, token: &str, repo: &str) {
        let (status, r) = self.call(token, "/v1/list", json!({"repo": repo})).await;
        assert_eq!(status, StatusCode::OK, "warm {repo}: {r}");
    }

    pub async fn read(
        &self,
        token: &str,
        repo: &str,
        rev: &str,
        path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> (StatusCode, Value) {
        let mut body = json!({"repo": repo, "rev": rev, "path": path});
        if let Some(s) = start_line {
            body["start_line"] = json!(s);
        }
        if let Some(e) = end_line {
            body["end_line"] = json!(e);
        }
        self.call(token, "/v1/read", body).await
    }

    /// Admin listener GET (`/metrics`, `/status`, `/readyz`, …); returns status and text body.
    pub async fn admin(&self, path: &str) -> (StatusCode, String) {
        let resp = gitfard::admin::router(self.config.clone(), self.cache.clone())
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }
}

fn render_config(cache_dir: &Path, spec: &ConfigSpec) -> String {
    let list = |xs: &[String]| {
        xs.iter()
            .map(|x| format!("{x:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = format!("allowlist = [{}]\n", list(&spec.allowlist));
    if !spec.denylist.is_empty() {
        out += &format!("denylist = [{}]\n", list(&spec.denylist));
    }
    out += &format!(
        "warm_list = [{}]\n\
         [server]\nlisten = \"127.0.0.1:0\"\ncache_dir = {:?}\n\
         [cache]\ndisk_budget = {:?}\ndisk_min_free = {:?}\n",
        list(&spec.warm_list),
        cache_dir.display().to_string(),
        spec.disk_budget,
        spec.disk_min_free
    );
    if !spec.extra.is_empty() {
        out += &spec.extra;
        out.push('\n');
    }
    if spec.search_repos.is_some() || !spec.search_extra.is_empty() || !spec.glossary.is_empty() {
        out += "[search]\n";
    }
    if let Some(repos) = &spec.search_repos {
        out += &format!("repos = [{}]\n", list(repos));
    }
    if !spec.search_extra.is_empty() {
        out += &spec.search_extra;
        out.push('\n');
    }
    if !spec.glossary.is_empty() {
        out += "[search.glossary]\n";
        for (word, aliases) in &spec.glossary {
            out += &format!("{word:?} = [{}]\n", list(aliases));
        }
    }
    for t in &spec.tokens {
        out += &format!("[[client_tokens]]\nid = {:?}\nhash = {:?}\n", t.id, t.hash);
        if let Some(scope) = &t.scope {
            out += &format!("scope = [{}]\n", list(scope));
        }
    }
    out
}

fn write_file(work: &Path, path: &str, data: &[u8]) {
    let full = work.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, data).unwrap();
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn commit(work: &Path, msg: &str) -> String {
    git(
        work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            msg,
        ],
    );
    git(work, &["rev-parse", "HEAD"]).trim().to_owned()
}
