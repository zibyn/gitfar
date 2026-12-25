//! Cross-repository search: shared server entry point, index publication and HTTP/MCP contract.

mod index;
mod text;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gitfar_proto::{
    SearchCoverage, SearchDiagnostics, SearchHit, SearchMode, SearchPrefer, SearchRequest,
    SearchResponse, SearchWarning, SEARCH_SNIPPET_BUDGET,
};
use tokio::sync::OwnedRwLockReadGuard;

use crate::admin::METRICS;
use crate::authz::{authorize, canonicalize};
use crate::cache::{Readiness, RepoCache};
use crate::config::{Config, ConfigHandle};
use crate::http::TokenCtx;
use index::{Engine, QueryInput, Snapshot};

/// Root of the persistent, independent index directory (`<cache_dir>/search`).
pub fn index_root(cache_dir: &Path) -> PathBuf {
    cache_dir.join("search")
}

/// Lazily created global writer/reader slot shared by every search and reconcile.
#[derive(Clone)]
pub struct Search {
    inner: Arc<SearchInner>,
}

struct SearchInner {
    root: PathBuf,
    engine: index::Shared,
}

impl Search {
    pub fn new(root: PathBuf) -> Search {
        Search {
            inner: Arc::new(SearchInner {
                root,
                engine: index::Shared::default(),
            }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }
}

struct SyncItem {
    url: String,
    path: PathBuf,
    _guard: OwnedRwLockReadGuard<()>,
}

struct SyncStatus {
    head: Option<String>,
    synced: bool,
}

/// Canonical repos configured for search that are also in `warm_list` and authorized by config.
pub fn enabled_repos(cfg: &Config) -> BTreeSet<String> {
    if !cfg.search.is_enabled() {
        return BTreeSet::new();
    }
    let warm: BTreeSet<&str> = cfg.warm_list.iter().map(String::as_str).collect();
    cfg.search
        .repos
        .iter()
        .filter(|url| warm.contains(url.as_str()) && authorize(cfg, None, url).is_ok())
        .cloned()
        .collect()
}

/// Background/periodic reconciliation: index locally ready enabled repos without any network.
pub async fn reconcile(cache: &Arc<RepoCache>) {
    let cfg = cache.config();
    if !cfg.search.is_enabled() {
        return;
    }
    let enabled = enabled_repos(&cfg);
    if enabled.is_empty() {
        return;
    }
    let mut items = Vec::new();
    for url in enabled {
        let Ok(cred) = authorize(&cfg, None, &url) else {
            continue;
        };
        if cache.readiness(&url, cred) != Readiness::Ready {
            continue;
        }
        let guard = cache.lock(&url).read_owned().await;
        let path = cache.path(&url);
        if path.exists() {
            items.push(SyncItem {
                url,
                path,
                _guard: guard,
            });
        }
    }
    if items.is_empty() {
        return;
    }
    let search = cache.search_index().clone();
    let res = tokio::task::spawn_blocking(move || {
        index::with_engine(&search.inner.engine, &search.inner.root, |engine| {
            sync_repos(engine, items);
            Ok(())
        })
    })
    .await;
    if let Err(e) = res {
        tracing::warn!(error = %e, "search reconcile task failed");
    }
}

fn sync_repos(engine: &mut Engine, items: Vec<SyncItem>) -> BTreeMap<String, SyncStatus> {
    let mut out = BTreeMap::new();
    for item in items {
        let status = match index::local_head(&item.path) {
            Ok(head) => {
                let head_s = head.to_string();
                let current = engine.state_now(&item.url).ok().flatten();
                let matches = current
                    .as_ref()
                    .is_some_and(|st| st.rules == text::RULES && st.commit == head_s);
                let synced = if matches {
                    true
                } else {
                    match engine.replace_repo(&item.url, &item.path, head) {
                        Ok(()) => true,
                        Err(e) => {
                            tracing::warn!(error = %e, "search index update failed");
                            false
                        }
                    }
                };
                SyncStatus {
                    head: Some(head_s),
                    synced,
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "search could not resolve local HEAD");
                SyncStatus {
                    head: None,
                    synced: false,
                }
            }
        };
        out.insert(item.url, status);
    }
    out
}

/// Shared server-side entry point for HTTP `POST /v2/search_code` (and later MCP/CLI).
pub async fn run(
    config: &ConfigHandle,
    cache: &Arc<RepoCache>,
    token: &TokenCtx,
    req: SearchRequest,
) -> Result<SearchResponse, gitfar_proto::ErrorBody> {
    let start = Instant::now();
    let res = run_inner(config, cache, token, req).await;
    let elapsed = start.elapsed();
    let code = match &res {
        Ok(_) => "ok".to_owned(),
        Err(e) => serde_json::to_value(e.error.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
    };
    let labels = vec![
        ("primitive", "search_code".to_owned()),
        ("code", code.clone()),
    ];
    METRICS.requests.get_or_create(&labels).inc();
    METRICS
        .duration
        .get_or_create(&labels)
        .observe(elapsed.as_secs_f64());
    if let Ok(r) = &res {
        if r.diagnostics
            .warnings
            .contains(&SearchWarning::ContextBudgetTruncated)
        {
            METRICS
                .truncations
                .get_or_create(&vec![("reason", "context_budget_truncated".into())])
                .inc();
        }
    }
    let (route, coverage, hits) = match &res {
        Ok(r) => (
            Some(r.diagnostics.route.name()),
            Some(coverage_name(r.diagnostics.coverage)),
            Some(r.hits.len()),
        ),
        Err(_) => (None, None, None),
    };
    // Never log the query, snippets, credentials, or target repo URLs (denied ones included).
    tracing::info!(
        primitive = "search_code",
        elapsed_ms = elapsed.as_millis() as u64,
        code,
        token = token.token_id,
        route,
        coverage,
        hits,
        "request"
    );
    res
}

fn coverage_name(c: SearchCoverage) -> &'static str {
    match c {
        SearchCoverage::Ready => "ready",
        SearchCoverage::Partial => "partial",
        SearchCoverage::NotReady => "not_ready",
    }
}

struct Prepared {
    tokens: Vec<String>,
    lang: Option<String>,
    path_prefix: Option<String>,
    prefer_tests: Option<bool>,
    k: usize,
}

fn prepare(req: &SearchRequest) -> Result<Prepared, gitfar_proto::ErrorBody> {
    req.validate().map_err(invalid)?;
    let path_prefix = match &req.path_prefix {
        Some(raw) => Some(normalize_path_prefix(raw).map_err(invalid)?),
        None => None,
    };
    let lang = req.lang.as_ref().map(|l| l.trim().to_ascii_lowercase());
    // Default preference is implementation; callers may ask for tests.
    let prefer_tests = Some(matches!(req.prefer, Some(SearchPrefer::Tests)));
    Ok(Prepared {
        tokens: text::query_tokens(&req.query),
        lang,
        path_prefix,
        prefer_tests,
        k: req.k(),
    })
}

fn normalize_path_prefix(raw: &str) -> Result<String, String> {
    let p = raw.trim();
    if p.is_empty() {
        return Err("path_prefix must not be blank".to_owned());
    }
    if p.starts_with('/') || p.contains('\\') || p.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("path_prefix must be a relative path".to_owned());
    }
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        return Err("path_prefix must not be blank".to_owned());
    }
    if p.split('/').any(|seg| matches!(seg, "" | "." | "..")) {
        return Err("path_prefix must contain only plain path segments".to_owned());
    }
    Ok(p.to_owned())
}

fn resolve_explicit(
    list: &[String],
    cfg: &Config,
    scope: Option<&[String]>,
    enabled: &BTreeSet<String>,
) -> Result<Vec<String>, gitfar_proto::ErrorBody> {
    let mut out = BTreeSet::new();
    for raw in list {
        let url = canonicalize(raw).map_err(invalid)?;
        if !enabled.contains(&url) || authorize(cfg, scope, &url).is_err() {
            return Err(not_found());
        }
        out.insert(url);
    }
    Ok(out.into_iter().collect())
}

fn not_found() -> gitfar_proto::ErrorBody {
    gitfar_proto::ErrorBody::new(gitfar_proto::ErrorCode::NotFound, "repository not found")
}

async fn run_inner(
    config: &ConfigHandle,
    cache: &Arc<RepoCache>,
    token: &TokenCtx,
    req: SearchRequest,
) -> Result<SearchResponse, gitfar_proto::ErrorBody> {
    let cfg = config.current();
    if !cfg.search.is_enabled() {
        return Err(gitfar_proto::ErrorBody::new(
            gitfar_proto::ErrorCode::NotFound,
            "not found",
        ));
    }
    let prepared = prepare(&req)?;
    let route = req.mode();
    let enabled = enabled_repos(&cfg);
    let scope = token.scope.as_deref();
    let targets: Vec<String> = match &req.repos {
        Some(list) => resolve_explicit(list, &cfg, scope, &enabled)?,
        None => enabled
            .iter()
            .filter(|url| authorize(&cfg, scope, url).is_ok())
            .cloned()
            .collect(),
    };
    if targets.is_empty() {
        return Ok(empty_response(route, SearchCoverage::Ready));
    }

    let mut ready_urls = BTreeSet::new();
    let mut sync_items = Vec::new();
    for url in &targets {
        let cred = authorize(&cfg, scope, url).ok().flatten();
        if cache.readiness(url, cred) != Readiness::Ready {
            continue;
        }
        let guard = cache.lock(url).read_owned().await;
        let path = cache.path(url);
        if path.exists() {
            ready_urls.insert(url.clone());
            sync_items.push(SyncItem {
                url: url.clone(),
                path,
                _guard: guard,
            });
        }
    }
    if sync_items.is_empty() {
        return Ok(empty_response(route, SearchCoverage::NotReady));
    }

    let target_paths: BTreeMap<String, PathBuf> =
        targets.iter().map(|u| (u.clone(), cache.path(u))).collect();
    let search = cache.search_index().clone();
    let out = tokio::task::spawn_blocking(move || {
        index::with_engine(&search.inner.engine, &search.inner.root, |engine| {
            let statuses = sync_repos(engine, sync_items);
            let snap = engine.snapshot();
            search_snapshot(
                &snap,
                &targets,
                &ready_urls,
                &statuses,
                &target_paths,
                &prepared,
                route,
            )
        })
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(out)
}

fn search_snapshot(
    snap: &Snapshot,
    targets: &[String],
    ready_urls: &BTreeSet<String>,
    statuses: &BTreeMap<String, SyncStatus>,
    target_paths: &BTreeMap<String, PathBuf>,
    prepared: &Prepared,
    route: SearchMode,
) -> Result<SearchResponse, String> {
    let mut usable: BTreeMap<String, String> = BTreeMap::new();
    let mut lagging = false;
    for url in targets {
        if !ready_urls.contains(url) {
            continue;
        }
        let Some(path) = target_paths.get(url) else {
            continue;
        };
        if let Some(st) = snap.state(url)? {
            if st.rules == text::RULES && index::commit_readable(path, &st.commit) {
                let current = statuses
                    .get(url)
                    .is_some_and(|s| s.synced && s.head.as_deref() == Some(st.commit.as_str()));
                if !current {
                    lagging = true;
                }
                usable.insert(url.clone(), st.commit);
            }
        }
    }
    let coverage = if usable.is_empty() {
        SearchCoverage::NotReady
    } else if usable.len() == targets.len() && !lagging {
        SearchCoverage::Ready
    } else {
        SearchCoverage::Partial
    };
    let mut hits = Vec::new();
    let mut warnings = Vec::new();
    if !usable.is_empty() {
        let docs = snap.search(&QueryInput {
            repos: usable.keys().cloned().collect(),
            tokens: prepared.tokens.clone(),
            lang: prepared.lang.clone(),
            path_prefix: prepared.path_prefix.clone(),
            prefer_tests: prepared.prefer_tests,
        })?;
        let mut used_chars = 0usize;
        for doc in docs {
            if hits.len() >= prepared.k {
                break;
            }
            let chars = doc.snippet.chars().count();
            if used_chars + chars > SEARCH_SNIPPET_BUDGET {
                if !warnings.contains(&SearchWarning::ContextBudgetTruncated) {
                    warnings.push(SearchWarning::ContextBudgetTruncated);
                }
                continue;
            }
            used_chars += chars;
            let resolved_commit = usable.get(&doc.repo).cloned().unwrap_or_default();
            hits.push(SearchHit {
                repo: doc.repo,
                resolved_commit,
                path: doc.path,
                start_line: doc.start_line,
                end_line: doc.end_line,
                lang: doc.lang,
                symbol: doc.symbol,
                snippet: doc.snippet,
            });
        }
    }
    Ok(SearchResponse {
        hits,
        diagnostics: SearchDiagnostics {
            route,
            warnings,
            coverage,
        },
    })
}

fn empty_response(route: SearchMode, coverage: SearchCoverage) -> SearchResponse {
    SearchResponse {
        hits: Vec::new(),
        diagnostics: SearchDiagnostics {
            route,
            warnings: Vec::new(),
            coverage,
        },
    }
}

fn invalid(why: impl Display) -> gitfar_proto::ErrorBody {
    gitfar_proto::ErrorBody::new(gitfar_proto::ErrorCode::InvalidArgument, why.to_string())
}

fn internal(e: impl Display) -> gitfar_proto::ErrorBody {
    tracing::error!(error = %e, "internal error");
    gitfar_proto::ErrorBody::new(gitfar_proto::ErrorCode::Internal, "internal error")
}
