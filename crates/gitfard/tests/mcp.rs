//! `/mcp` (spec §3.2) end to end with an rmcp client, against a `file://` fixture upstream.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitfard::cache::RepoCache;
use gitfard::config::ConfigHandle;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt as _;

// sha256("gfr_good") as in tests/auth.rs.
const GLOBAL: &str = "sha256:d8ad68507997592ff320792b0431158f1063b40b9bd0d87d8f668c6b7c49281f";
const REPO: &str = "https://example.com/acme/x.git";
const VISIBLE: &str = "example.com/acme/visible";
const HIDDEN: &str = "example.com/acme/hidden";
const SCOPED_TOKEN: &str = "gfr_scoped";
const WORD: &str = "E_0042_00_07";

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}");
    String::from_utf8(o.stdout).unwrap()
}

struct Fx {
    _tmp: TempDir,
    sha: String,
    shas: BTreeMap<String, String>,
    app: axum::Router,
    cache: Arc<RepoCache>,
    cache_dir: PathBuf,
}

fn add_repo(root: &Path, url: &str, files: &[(&str, &[u8])]) -> String {
    let work = root.join("work").join(url);
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "trunk"]);
    for (path, data) in files {
        let full = work.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, data).unwrap();
    }
    git(&work, &["add", "-A"]);
    git(
        &work,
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
    let sha = git(&work, &["rev-parse", "HEAD"]).trim().to_owned();
    let up = root.join("up").join(format!("{url}.git"));
    std::fs::create_dir_all(up.parent().unwrap()).unwrap();
    git(&work, &["clone", "-q", "--bare", ".", up.to_str().unwrap()]);
    sha
}

fn app_from_config(tmp: &Path, config_text: &str) -> (axum::Router, Arc<RepoCache>) {
    let cfg = tmp.join("gitfard.toml");
    std::fs::write(&cfg, config_text).unwrap();
    let config = Arc::new(ConfigHandle::load(&cfg).unwrap());
    let base = format!("file://{}/up/", tmp.display());
    let cache = Arc::new(
        RepoCache::open(config.clone())
            .unwrap()
            .with_upstream(&base, Path::new("git")),
    );
    (gitfard::http::router(config, cache.clone()), cache)
}

fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

impl Fx {
    fn new() -> Fx {
        let tmp = TempDir::new().unwrap();
        let many: String = (1..=500).map(|i| format!("line {i}\n")).collect();
        let sha = add_repo(
            tmp.path(),
            "example.com/acme/x",
            &[("a.txt", b"alpha\nbeta\n"), ("many.txt", many.as_bytes())],
        );
        let cache_dir = tmp.path().join("cache");
        let cfg = format!(
            "allowlist = [\"example.com/acme\"]\n\
             [server]\nlisten = \"127.0.0.1:0\"\ncache_dir = \"{}\"\n\
             public_hosts = [\"127.0.0.1\"]\nallowed_origins = [\"https://good.example:*\"]\n\
             [cache]\ndisk_budget = \"1GB\"\ndisk_min_free = \"0B\"\n\
             [[client_tokens]]\nid = \"all\"\nhash = \"{GLOBAL}\"\n",
            cache_dir.display()
        );
        let (app, cache) = app_from_config(tmp.path(), &cfg);
        let shas = BTreeMap::from([("example.com/acme/x".to_owned(), sha.clone())]);
        Fx {
            _tmp: tmp,
            sha,
            shas,
            app,
            cache,
            cache_dir,
        }
    }

    fn search_enabled() -> Fx {
        let tmp = TempDir::new().unwrap();
        let visible_sha = add_repo(
            tmp.path(),
            VISIBLE,
            &[
                (
                    "src/retry.rs",
                    b"pub fn retry() { let code = \"E_0042_00_07\"; }\n",
                ),
                (
                    "src/refund.rs",
                    b"pub fn refund_and_retry() { let refund = 1; let retry = 2; }\n",
                ),
            ],
        );
        let hidden_sha = add_repo(
            tmp.path(),
            HIDDEN,
            &[("src/secret.rs", b"const SECRET: &str = \"E_0042_00_07\";\n")],
        );
        let cache_dir = tmp.path().join("cache");
        let cfg = format!(
            "allowlist = [\"example.com/acme\"]\n\
             warm_list = [\"{VISIBLE}\", \"{HIDDEN}\"]\n\
             [server]\nlisten = \"127.0.0.1:0\"\ncache_dir = \"{}\"\n\
             public_hosts = [\"127.0.0.1\"]\nallowed_origins = [\"https://good.example:*\"]\n\
             [cache]\ndisk_budget = \"1GB\"\ndisk_min_free = \"0B\"\n\
             [search]\nrepos = [\"{VISIBLE}\", \"{HIDDEN}\"]\n\
             [search.glossary]\nrefund = [\"退款\"]\nretry = [\"重试\"]\n\
             [[client_tokens]]\nid = \"all\"\nhash = \"{GLOBAL}\"\n\
             [[client_tokens]]\nid = \"scoped\"\nhash = \"{}\"\nscope = [\"{VISIBLE}\"]\n",
            cache_dir.display(),
            token_hash(SCOPED_TOKEN)
        );
        let (app, cache) = app_from_config(tmp.path(), &cfg);
        let shas = BTreeMap::from([
            (VISIBLE.to_owned(), visible_sha.clone()),
            (HIDDEN.to_owned(), hidden_sha),
        ]);
        Fx {
            _tmp: tmp,
            sha: visible_sha,
            shas,
            app,
            cache,
            cache_dir,
        }
    }

    async fn client(&self) -> RunningService<RoleClient, ()> {
        self.client_with("gfr_good").await
    }

    async fn client_with(&self, token: &str) -> RunningService<RoleClient, ()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = self.app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let t = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
                .auth_header(token),
        );
        ().serve(t).await.unwrap()
    }

    async fn http_json(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::post(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Raw `initialize` POST through the router, for HTTP-layer checks.
    async fn raw(&self, headers: &[(&str, &str)]) -> StatusCode {
        let mut req = Request::post("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"t","version":"0"}}});
        let req = req.body(Body::from(body.to_string())).unwrap();
        self.app.clone().oneshot(req).await.unwrap().status()
    }
}

async fn call(c: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> CallToolResult {
    let args = args.as_object().unwrap().clone();
    c.call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap()
}

fn text(r: &CallToolResult) -> String {
    r.content[0].as_text().unwrap().text.clone()
}

fn required(schema: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut r: Vec<String> = serde_json::from_value(schema["required"].clone()).unwrap();
    r.sort();
    r
}

#[tokio::test]
async fn lists_six_remote_tools_that_accept_a_cursor_alone() {
    let fx = Fx::new();
    let c = fx.client().await;
    let tools = c.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names, ["read", "grep", "list", "log", "show", "blame"]);
    for t in &tools {
        let desc = t.description.as_deref().unwrap();
        assert!(desc.contains("REMOTE repository"), "{desc}");
        assert!(t.input_schema.get("required").is_none(), "{}", t.name);
        assert!(t.input_schema["properties"].get("cursor").is_some());
        assert!(t.input_schema["properties"].get("repo").is_some());
        let out = t.output_schema.as_ref().unwrap();
        assert!(out["properties"].get("resolved_commit").is_some());
    }
    c.cancel().await.unwrap();
}

#[tokio::test]
async fn read_and_grep_return_text_with_footer_and_structured_content() {
    let fx = Fx::new();
    let c = fx.client().await;

    let r = call(&c, "read", json!({"repo": REPO, "path": "a.txt"})).await;
    assert_eq!(r.is_error, Some(false));
    let footer = format!("[resolved_commit={}]", fx.sha);
    assert_eq!(text(&r), format!("     1\talpha\n     2\tbeta\n{footer}"));
    let s = r.structured_content.unwrap();
    assert_eq!(s["text"], "     1\talpha\n     2\tbeta\n");
    assert_eq!(s["resolved_commit"], fx.sha);

    let r = call(&c, "grep", json!({"repo": REPO, "pattern": "beta"})).await;
    assert_eq!(r.is_error, Some(false));
    assert!(text(&r).contains("a.txt"), "{}", text(&r));
    assert!(text(&r).ends_with(&footer), "{}", text(&r));
    c.cancel().await.unwrap();
}

#[tokio::test]
async fn cursor_from_footer_continues_reading() {
    let fx = Fx::new();
    let c = fx.client().await;
    let r = call(&c, "read", json!({"repo": REPO, "path": "many.txt"})).await;
    let t = text(&r);
    let footer = t.lines().last().unwrap();
    let prefix = format!("[resolved_commit={} truncated=true next=", fx.sha);
    let next = footer
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| panic!("{footer}"));
    assert_eq!(r.structured_content.unwrap()["next"], next);

    let r = call(&c, "read", json!({ "cursor": next })).await;
    assert_eq!(r.is_error, Some(false), "{}", text(&r));
    assert!(text(&r).starts_with("   201\tline 201\n"), "{}", text(&r));
    c.cancel().await.unwrap();
}

#[tokio::test]
async fn domain_errors_are_tool_errors_with_code_prefix() {
    let fx = Fx::new();
    let c = fx.client().await;
    let r = call(&c, "read", json!({"repo": REPO, "path": "nope"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(text(&r).starts_with("path_not_found: "), "{}", text(&r));
    let r = call(&c, "read", json!({"repo": REPO})).await;
    assert!(text(&r).starts_with("invalid_argument: "), "{}", text(&r));
    c.cancel().await.unwrap();
}

#[tokio::test]
async fn search_code_is_opt_in_and_readable() {
    // Disabled: only the six existing primitives are listed and search_code cannot be called.
    let off = Fx::new();
    let c = off.client().await;
    let names: Vec<_> = c
        .list_all_tools()
        .await
        .unwrap()
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    assert_eq!(names, ["read", "grep", "list", "log", "show", "blame"]);
    let disabled = c
        .call_tool(
            CallToolRequestParams::new("search_code".to_owned())
                .with_arguments(json!({"query": WORD}).as_object().unwrap().clone()),
        )
        .await;
    assert!(
        disabled.is_err(),
        "disabled search_code must not be callable: {disabled:?}"
    );
    assert!(
        !off.cache_dir.join("search").exists(),
        "disabled search must not create an index"
    );
    c.cancel().await.unwrap();

    // Enabled: search_code is advertised with shared request/response schemas and no cursor.
    let fx = Fx::search_enabled();
    for repo in [VISIBLE, HIDDEN] {
        let (status, r) = fx
            .http_json("/v1/list", "gfr_good", json!({"repo": repo}))
            .await;
        assert_eq!(status, StatusCode::OK, "warm {repo}: {r}");
    }
    fx.cache.search_index().wait_idle().await;
    let c = fx.client().await;
    let tools = c.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(
        names,
        [
            "read",
            "grep",
            "list",
            "log",
            "show",
            "blame",
            "search_code"
        ]
    );
    let tool = tools.iter().find(|t| t.name == "search_code").unwrap();
    assert_eq!(required(&tool.input_schema), ["query"]);
    assert_eq!(tool.input_schema["additionalProperties"], false);
    assert!(tool.input_schema["properties"]["repos"].is_object());
    let input_text = serde_json::to_string(tool.input_schema.as_ref()).unwrap();
    for mode in ["token", "definition", "words", "auto", "literal"] {
        assert!(
            input_text.contains(&format!("\"{mode}\"")),
            "shared modes advertise {mode}: {input_text}"
        );
    }
    assert!(
        tool.input_schema["properties"].get("cursor").is_none(),
        "search_code must not inject the single-repo cursor"
    );
    assert!(tool
        .description
        .as_deref()
        .unwrap()
        .contains("REMOTE repositories"));
    let out = tool.output_schema.as_ref().unwrap();
    assert_eq!(required(out), ["diagnostics", "hits"]);
    assert!(out["properties"]["hits"].is_object());
    assert!(out["properties"]["diagnostics"].is_object());

    // query is required and unknown fields (including a single-repo cursor) are rejected.
    for args in [json!({}), json!({"query": WORD, "cursor": "CUR"})] {
        let r = call(&c, "search_code", args).await;
        assert_eq!(r.is_error, Some(true));
        assert!(text(&r).starts_with("invalid_argument: "), "{}", text(&r));
    }

    // Global token: content carries every hit's read coordinates plus diagnostics, and each
    // hit can be read back through the original read tool at its own resolved commit.
    let r = call(&c, "search_code", json!({"query": WORD})).await;
    assert_eq!(r.is_error, Some(false), "{}", text(&r));
    let s = r.structured_content.clone().unwrap();
    assert_eq!(
        s["diagnostics"],
        json!({"route": "token", "warnings": [], "coverage": "ready"})
    );
    let hits = s["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{s}");
    let repos: BTreeSet<&str> = hits.iter().map(|h| h["repo"].as_str().unwrap()).collect();
    assert_eq!(repos, BTreeSet::from([VISIBLE, HIDDEN]));
    let body = text(&r);
    assert!(
        !body.contains("[resolved_commit="),
        "no fabricated single-repo footer: {body}"
    );
    assert!(
        body.contains("route=token") && body.contains("coverage=ready"),
        "{body}"
    );
    for hit in hits {
        let repo = hit["repo"].as_str().unwrap();
        let sha = hit["resolved_commit"].as_str().unwrap();
        assert_eq!(sha, fx.shas[repo]);
        assert_eq!(sha.len(), 40);
        let path = hit["path"].as_str().unwrap();
        let start = hit["start_line"].as_u64().unwrap();
        let end = hit["end_line"].as_u64().unwrap();
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(
            body.contains(&format!("{repo} {path}:{start}-{end} {sha}")),
            "content must carry read coordinates: {body}"
        );
        assert!(body.contains(snippet.trim_end()), "{body}");

        let read = call(
            &c,
            "read",
            json!({"repo": repo, "rev": sha, "path": path, "start_line": start, "end_line": end}),
        )
        .await;
        assert_eq!(read.is_error, Some(false), "{}", text(&read));
        let sr = read.structured_content.unwrap();
        assert_eq!(sr["resolved_commit"], sha);
        let read_lines: Vec<&str> = sr["text"]
            .as_str()
            .unwrap()
            .lines()
            .map(|l| l.split_once('\t').unwrap().1)
            .collect();
        let snippet_lines: Vec<&str> = snippet.lines().collect();
        assert_eq!(read_lines, snippet_lines, "read-back differs from snippet");
    }
    c.cancel().await.unwrap();

    // A restricted client token sees the same visible set through MCP and HTTP.
    let scoped = fx.client_with(SCOPED_TOKEN).await;
    let mcp = call(&scoped, "search_code", json!({"query": WORD})).await;
    assert_eq!(mcp.is_error, Some(false), "{}", text(&mcp));
    let mcp_hits = mcp.structured_content.clone().unwrap()["hits"].clone();
    let mcp_array = mcp_hits.as_array().unwrap();
    assert_eq!(mcp_array.len(), 1, "{mcp_hits}");
    assert_eq!(mcp_array[0]["repo"], VISIBLE, "{mcp_hits}");
    assert!(!text(&mcp).contains(HIDDEN), "{}", text(&mcp));
    let (status, http) = fx
        .http_json("/v2/search_code", SCOPED_TOKEN, json!({"query": WORD}))
        .await;
    assert_eq!(status, StatusCode::OK, "{http}");
    assert_eq!(http["hits"], mcp_hits, "MCP and HTTP must agree");
    assert!(!http.to_string().contains(HIDDEN), "{http}");

    // Naming a repo outside the token scope is not_found and does not disclose it.
    let denied = call(
        &scoped,
        "search_code",
        json!({"query": WORD, "repos": [HIDDEN]}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    assert!(
        text(&denied).starts_with("not_found: "),
        "{}",
        text(&denied)
    );
    assert!(!text(&denied).contains(HIDDEN), "{}", text(&denied));
    let (status, http_denied) = fx
        .http_json(
            "/v2/search_code",
            SCOPED_TOKEN,
            json!({"query": WORD, "repos": [HIDDEN]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{http_denied}");
    assert_eq!(http_denied["error"]["code"], "not_found");
    assert!(!http_denied.to_string().contains(HIDDEN), "{http_denied}");
    scoped.cancel().await.unwrap();

    // Host, Origin and Bearer validation remain enforced on the search-enabled instance.
    let auth = ("authorization", "Bearer gfr_good");
    let host = ("host", "127.0.0.1:8080");
    assert_eq!(fx.raw(&[host]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        fx.raw(&[auth, ("host", "evil.example")]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fx.raw(&[auth, host, ("origin", "https://evil.example")])
            .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fx.raw(&[auth, host, ("origin", "https://good.example")])
            .await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn search_code_renders_actual_route_and_fallback_warnings() {
    let fx = Fx::search_enabled();
    for repo in [VISIBLE, HIDDEN] {
        let (status, r) = fx
            .http_json("/v1/list", "gfr_good", json!({"repo": repo}))
            .await;
        assert_eq!(status, StatusCode::OK, "warm {repo}: {r}");
    }
    fx.cache.search_index().wait_idle().await;
    let c = fx.client().await;

    // Structured identifier with no exact full-word hit falls back to words.
    let auto = call(&c, "search_code", json!({"query": "retry_code"})).await;
    assert_eq!(auto.is_error, Some(false), "{}", text(&auto));
    let s = auto.structured_content.clone().unwrap();
    assert_eq!(s["diagnostics"]["route"], "words", "{s}");
    assert_eq!(
        s["diagnostics"]["warnings"],
        json!(["auto_fallback"]),
        "{s}"
    );
    let body = text(&auto);
    assert!(
        body.contains("route=words") && body.contains("warnings=auto_fallback"),
        "{body}"
    );

    // Chinese business question hits glossary concepts only after the strict query is empty.
    let glossary = call(&c, "search_code", json!({"query": "退款失败如何重试"})).await;
    assert_eq!(glossary.is_error, Some(false), "{}", text(&glossary));
    let s = glossary.structured_content.clone().unwrap();
    assert_eq!(s["diagnostics"]["route"], "words", "{s}");
    assert_eq!(
        s["diagnostics"]["warnings"],
        json!(["glossary_concepts_only"]),
        "{s}"
    );
    let hits = s["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{s}");
    assert_eq!(hits[0]["path"], "src/refund.rs", "{s}");
    let body = text(&glossary);
    assert!(
        body.contains("route=words") && body.contains("warnings=glossary_concepts_only"),
        "{body}"
    );
    c.cancel().await.unwrap();
}

#[tokio::test]
async fn http_layer_rejects_missing_token_foreign_host_and_origin() {
    let fx = Fx::new();
    let auth = ("authorization", "Bearer gfr_good");
    let host = ("host", "127.0.0.1:8080");
    assert_eq!(fx.raw(&[host]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(fx.raw(&[auth, host]).await, StatusCode::OK);
    assert_eq!(
        fx.raw(&[auth, ("host", "evil.example")]).await,
        StatusCode::FORBIDDEN
    );
    let origin = |o| [auth, host, ("origin", o)];
    assert_eq!(
        fx.raw(&origin("https://evil.example")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fx.raw(&origin("https://good.example")).await,
        StatusCode::OK
    );
}
