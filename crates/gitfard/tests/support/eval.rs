//! Helpers for the offline evaluation harness (ticket 12): deterministic local Git upstreams,
//! direct Git reads/scans for verification, real HTTP/CLI/MCP clients, and process measurements.
//! Not a production interface; included only by `tests/search_eval.rs`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use gitfard::cache::RepoCache;
use gitfard::config::ConfigHandle;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

pub const FIXED_DATE: &str = "2001-01-01T00:00:00 +0000";
pub const FIXED_AUTHOR: &str = "Eval Author <eval@example.invalid>";

pub fn git_output(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Eval Author")
        .env("GIT_AUTHOR_EMAIL", "eval@example.invalid")
        .env("GIT_COMMITTER_NAME", "Eval Author")
        .env("GIT_COMMITTER_EMAIL", "eval@example.invalid")
        .env("GIT_AUTHOR_DATE", FIXED_DATE)
        .env("GIT_COMMITTER_DATE", FIXED_DATE)
        .output()
        .unwrap()
}

pub fn git_string(dir: &Path, args: &[&str]) -> String {
    let out = git_output(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = git_output(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn write_file(work: &Path, path: &str, data: &[u8]) {
    let full = work.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, data).unwrap();
}

fn commit_with_fixed_metadata(work: &Path, message: &str) -> String {
    git_string(work, &["add", "-A"]);
    git_string(work, &["commit", "-qm", message]);
    git_string(work, &["rev-parse", "HEAD"]).trim().to_owned()
}

/// Creates a work tree and bare upstream under `<root>/work/<url>` and `<root>/up/<url>.git`
/// with a deterministic commit (fixed author/date). Safe to run concurrently for distinct URLs.
pub fn init_upstream_repo(root: &Path, url: &str, files: &[(String, Vec<u8>)]) -> String {
    let work = root.join("work").join(url);
    std::fs::create_dir_all(&work).unwrap();
    git_string(&work, &["init", "-q", "-b", "trunk"]);
    for (path, data) in files {
        write_file(&work, path, data);
    }
    let sha = commit_with_fixed_metadata(&work, "init");
    let upstream = root.join("up").join(format!("{url}.git"));
    std::fs::create_dir_all(upstream.parent().unwrap()).unwrap();
    git_string(
        &work,
        &["clone", "-q", "--bare", ".", upstream.to_str().unwrap()],
    );
    sha
}

/// Commits rewritten/added/removed files in the work tree, pushes the branch to the upstream,
/// and returns the new commit SHA. Files with `None` are removed.
pub fn commit_and_push(
    root: &Path,
    url: &str,
    files: &[(String, Option<Vec<u8>>)],
    message: &str,
) -> String {
    let work = root.join("work").join(url);
    for (path, data) in files {
        let full = work.join(path);
        match data {
            Some(data) => write_file(&work, path, data),
            None => {
                let _ = std::fs::remove_file(&full);
            }
        }
    }
    let sha = commit_with_fixed_metadata(&work, message);
    let upstream = root.join("up").join(format!("{url}.git"));
    git_string(
        &work,
        &[
            "push",
            "-q",
            upstream.to_str().unwrap(),
            "HEAD:refs/heads/trunk",
        ],
    );
    sha
}

/// Fetches a pushed commit into the cached bare clone and updates its default branch without
/// triggering the search scheduler, so callers can observe lag before reconciliation.
pub fn sync_cached_bare(cache_dir: &Path, url: &str, root: &Path, sha: &str) {
    let cached = cache_dir.join("repos").join(format!("{url}.git"));
    let upstream = root.join("up").join(format!("{url}.git"));
    git_string(
        &cached,
        &[
            "fetch",
            "-q",
            upstream.to_str().unwrap(),
            "refs/heads/trunk",
        ],
    );
    git_string(&cached, &["update-ref", "refs/heads/trunk", sha]);
    git_string(&cached, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
}

/// Resets a work tree, upstream and cached bare branch to `sha` (used to restore the initial
/// commit between off/on update-cost measurements).
pub fn reset_repo_to(root: &Path, cache_dir: &Path, url: &str, sha: &str) {
    let work = root.join("work").join(url);
    git_string(&work, &["reset", "-q", "--hard", sha]);
    let upstream = root.join("up").join(format!("{url}.git"));
    git_string(&upstream, &["update-ref", "refs/heads/trunk", sha]);
    let cached = cache_dir.join("repos").join(format!("{url}.git"));
    git_string(&cached, &["update-ref", "refs/heads/trunk", sha]);
}

pub fn cached_bare(cache_dir: &Path, url: &str) -> PathBuf {
    cache_dir.join("repos").join(format!("{url}.git"))
}

pub fn upstream_bare(root: &Path, url: &str) -> PathBuf {
    root.join("up").join(format!("{url}.git"))
}

pub fn git_show(bare: &Path, sha: &str, path: &str) -> Vec<u8> {
    git_bytes(bare, &["show", &format!("{sha}:{path}")])
}

pub fn git_commit_exists(bare: &Path, sha: &str) -> bool {
    git_output(bare, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .status
        .success()
}

pub fn git_lines(bare: &Path, sha: &str, path: &str) -> Vec<String> {
    let bytes = git_show(bare, sha, path);
    let text = String::from_utf8_lossy(&bytes);
    text.split_inclusive('\n').map(str::to_owned).collect()
}

/// Splits `git log -1 --format=%B` style text? Not needed; kept minimal.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMatch {
    pub path: String,
    pub line: u32,
}

/// Untruncated exact, case-sensitive scan of one commit across all blobs, including files the
/// index would skip. Single-line queries use `git grep -a -F`; multiline queries inspect blobs
/// directly through Git so spans crossing segment boundaries are still found.
pub fn raw_exact_scan(bare: &Path, sha: &str, query: &str) -> Vec<RawMatch> {
    if !query.contains('\n') {
        let out = git_output(
            bare,
            &["grep", "-a", "-n", "-F", "--full-name", "-e", query, sha],
        );
        if out.status.code() == Some(1) {
            return Vec::new();
        }
        assert!(
            out.status.success(),
            "git grep {query:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let mut out_matches = Vec::new();
        for line in text.lines() {
            // `<sha>:<path>:<line>:<content>` (the rev prefix is present for a tree-ish).
            let mut parts = line.splitn(4, ':');
            let _rev = parts.next();
            let path = parts.next();
            let lineno = parts.next();
            let (Some(path), Some(lineno)) = (path, lineno) else {
                continue;
            };
            let Ok(line) = lineno.parse::<u32>() else {
                continue;
            };
            out_matches.push(RawMatch {
                path: path.to_owned(),
                line,
            });
        }
        return out_matches;
    }
    let tree = git_bytes(bare, &["ls-tree", "-r", "-z", sha]);
    let mut out = Vec::new();
    for rec in tree.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab]);
        let path = String::from_utf8_lossy(&rec[tab + 1..]).into_owned();
        let oid = meta.split_whitespace().nth(2).unwrap_or_default();
        if oid.is_empty() {
            continue;
        }
        let data = git_bytes(bare, &["cat-file", "blob", oid]);
        let mut from = 0usize;
        while let Some(rel) = find_bytes(&data[from..], query.as_bytes()) {
            let at = from + rel;
            let line = data[..at].iter().filter(|&&b| b == b'\n').count() as u32 + 1;
            out.push(RawMatch {
                path: path.clone(),
                line,
            });
            from = at + query.len();
        }
    }
    out
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Index eligibility rules mirrored from the documented search rules; returns the skip reason.
pub fn skip_reason(data: &[u8]) -> Option<&'static str> {
    if data.len() > 512 * 1024 {
        return Some("too_large");
    }
    if data.contains(&0) {
        return Some("binary");
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return Some("non_utf8");
    };
    if text.split_inclusive('\n').any(|line| {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        line.chars().count() > 3200
    }) {
        return Some("long_line");
    }
    None
}

/// Returns the first 1-based line number containing `needle` (literal substring).
pub fn line_of(content: &str, needle: &str) -> u32 {
    content
        .lines()
        .position(|l| l.contains(needle))
        .map(|i| i as u32 + 1)
        .unwrap_or_else(|| panic!("needle {needle:?} not found"))
}

pub fn resident_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
            {
                return kb * 1024;
            }
        }
    }
    0
}

pub fn hardware_summary() -> String {
    let cpu_model = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_owned()))
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    let mem_kb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let uname = Command::new("uname")
        .args(["-srmo"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let git = Command::new("git")
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let rustc = Command::new("rustc")
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    format!(
        "cpu=\"{cpu_model}\" logical_cpus={cpus} mem_total_kb={mem_kb} kernel=\"{uname}\" \
         git=\"{git}\" rustc=\"{rustc}\""
    )
}

pub struct RunningServer {
    pub api: SocketAddr,
    pub admin: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningServer {
    pub async fn stop(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }
}

pub async fn start_server(config: Arc<ConfigHandle>, cache: Arc<RepoCache>) -> RunningServer {
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = api_listener.local_addr().unwrap();
    let admin = admin_listener.local_addr().unwrap();
    let api_app = gitfard::http::router(config.clone(), cache.clone());
    let admin_app = gitfard::admin::router(config, cache);
    let api_task = tokio::spawn(async move {
        let _ = axum::serve(api_listener, api_app).await;
    });
    let admin_task = tokio::spawn(async move {
        let _ = axum::serve(admin_listener, admin_app).await;
    });
    RunningServer {
        api,
        admin,
        tasks: vec![api_task, admin_task],
    }
}

fn decode_chunked(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = body.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(
            String::from_utf8_lossy(&body[..pos])
                .split(';')
                .next()
                .unwrap_or(""),
            16,
        )
        .unwrap_or(0);
        body = &body[pos + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(body.len());
        out.extend_from_slice(&body[..take]);
        body = &body[take..];
        if body.starts_with(b"\r\n") {
            body = &body[2..];
        }
    }
    out
}

/// Minimal HTTP/1.1 client over a real TCP socket (`Connection: close`), used to exercise the
/// running server and admin listeners exactly as deployed clients do.
pub async fn http_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
) -> (u16, Vec<u8>) {
    let mut stream = tokio::time::timeout(Duration::from_secs(60), TcpStream::connect(addr))
        .await
        .expect("connect timeout")
        .expect("connect");
    let body = body.unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str("\r\n");
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    tokio::time::timeout(Duration::from_secs(60), stream.write_all(&req))
        .await
        .expect("write timeout")
        .unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let split;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut tmp))
            .await
            .expect("read header timeout")
            .unwrap();
        assert!(n > 0, "connection closed before HTTP headers");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            split = pos;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let mut body = buf[split + 4..].to_vec();
    let lower = head.to_ascii_lowercase();
    let content_length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    let chunked = lower.contains("transfer-encoding: chunked");
    if let Some(len) = content_length {
        while body.len() < len {
            let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut tmp))
                .await
                .expect("read body timeout")
                .unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(len);
    } else if chunked {
        while !body.ends_with(b"0\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut tmp))
                .await
                .expect("read chunked timeout")
                .unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body = decode_chunked(&body);
    } else {
        loop {
            let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut tmp))
                .await
                .expect("read eof timeout")
                .unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
    }
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body)
}

pub async fn http_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let bytes = body.map(|v| v.to_string().into_bytes());
    let (status, payload) = http_raw(addr, method, path, token, bytes.as_deref()).await;
    let value = if payload.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&payload)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&payload).into_owned()))
    };
    (status, value)
}

pub async fn admin_json(addr: SocketAddr, path: &str) -> (u16, Value) {
    http_json(addr, "GET", path, None, None).await
}

pub async fn admin_text(addr: SocketAddr, path: &str) -> (u16, String) {
    let (status, payload) = http_raw(addr, "GET", path, None, None).await;
    (status, String::from_utf8_lossy(&payload).into_owned())
}

pub fn api_ok(status: u16) -> bool {
    status == StatusCode::OK.as_u16()
}

pub fn gitfar_bin() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let candidate = exe
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("gitfar"))
        .unwrap_or_else(|| PathBuf::from("gitfar"));
    assert!(
        candidate.exists(),
        "release CLI binary not found at {}; run `cargo build --release --locked -p gitfar -p gitfard` first",
        candidate.display()
    );
    candidate
}

pub struct CliOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs the built `gitfar` CLI against a live server with isolated config paths.
pub fn run_cli(server: SocketAddr, token: &str, args: &[&str], home: &Path) -> CliOutput {
    let bin = gitfar_bin();
    let output = Command::new(bin)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GITFAR_URL", format!("http://{server}"))
        .env("GITFAR_TOKEN", token)
        .args(args)
        .output()
        .unwrap();
    CliOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub async fn mcp_client(server: SocketAddr, token: &str) -> RunningService<RoleClient, ()> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{server}/mcp"))
            .auth_header(token),
    );
    ().serve(transport).await.unwrap()
}

pub async fn mcp_call(
    client: &RunningService<RoleClient, ()>,
    tool: &str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let arguments = args.as_object().unwrap().clone();
    client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments))
        .await
        .unwrap()
}

pub fn mcp_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

pub fn mcp_structured(result: &rmcp::model::CallToolResult) -> Value {
    result.structured_content.clone().unwrap_or(Value::Null)
}

/// Tiny deterministic PRNG (SplitMix64) so corpus generation needs no external state.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() as usize) % items.len()]
    }
}

/// Aggregated skip counts by reason for a generated corpus, used for reporting alongside the
/// index's own excluded counters.
pub fn merge_counts(target: &mut BTreeMap<String, u64>, source: &BTreeMap<String, u64>) {
    for (k, v) in source {
        *target.entry(k.clone()).or_default() += v;
    }
}

/// Writes desensitized evaluation output under a temporary directory (never `bench/` or the
/// repository). Returns the output directory for the report.
pub fn write_eval_output(name: &str, value: &Value) -> PathBuf {
    let dir = std::env::var_os("GITFAR_EVAL_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("gitfar-search-eval-{}", std::process::id()))
        });
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_vec_pretty(value).unwrap(),
    )
    .unwrap();
    dir
}
