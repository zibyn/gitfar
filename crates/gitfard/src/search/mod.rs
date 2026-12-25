//! Cross-repository search: shared server entry point, index publication and HTTP/MCP contract.

mod index;
mod syntax;
mod text;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arc_swap::ArcSwapOption;
use tokio::sync::watch;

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
use index::{
    DefinitionQuery, Engine, LiteralQuery, QueryInput, QueryMatcher, Snapshot, WordsQuery,
};

/// Rendered plain text (hit headers, snippets and diagnostics footer) is capped at 64 KiB.
const SEARCH_PLAIN_BYTE_BUDGET: usize = 64 * 1024;
/// Reserved before snippets so routing and warning diagnostics always fit.
const DIAGNOSTICS_RESERVE_BYTES: usize = 512;

/// Root of the persistent, independent index directory (`<cache_dir>/search`).
pub fn index_root(cache_dir: &Path) -> PathBuf {
    cache_dir.join("search")
}

/// Single background writer and immutable read snapshots shared by search and reconcile.
#[derive(Clone)]
pub struct Search {
    inner: Arc<SearchInner>,
}

struct SearchInner {
    root: PathBuf,
    engine: index::Shared,
    snapshot: ArcSwapOption<Snapshot>,
    queue: Mutex<Queue>,
    idle: watch::Sender<bool>,
    was_enabled: AtomicBool,
}

#[derive(Default)]
struct Queue {
    full: bool,
    pending: BTreeSet<String>,
    running: bool,
}

enum Work {
    Full,
    Repo(String),
}

impl Search {
    pub fn new(root: PathBuf) -> Search {
        let (idle, _) = watch::channel(true);
        Search {
            inner: Arc::new(SearchInner {
                root,
                engine: index::Shared::default(),
                snapshot: ArcSwapOption::empty(),
                queue: Mutex::new(Queue::default()),
                idle,
                was_enabled: AtomicBool::new(false),
            }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.inner.snapshot.load_full()
    }

    fn publish(&self, snapshot: Snapshot) {
        self.inner.snapshot.store(Some(Arc::new(snapshot)));
    }

    /// Waits until the single background writer has no queued or running work (tests/fixtures).
    pub async fn wait_idle(&self) {
        let mut rx = self.inner.idle.subscribe();
        let _ = rx.wait_for(|idle| *idle).await;
    }

    fn enqueue_full(&self) -> bool {
        let mut q = self.inner.queue.lock().unwrap();
        q.full = true;
        if q.running {
            return false;
        }
        q.running = true;
        self.inner.idle.send_replace(false);
        true
    }

    fn enqueue_repo(&self, url: String) -> bool {
        let mut q = self.inner.queue.lock().unwrap();
        q.pending.insert(url);
        if q.running {
            return false;
        }
        q.running = true;
        self.inner.idle.send_replace(false);
        true
    }
}

fn spawn_worker_if_needed(cache: &Arc<RepoCache>, enqueue: impl FnOnce(&Search) -> bool) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let search = cache.search_index();
    if enqueue(search) {
        handle.spawn(worker(cache.clone(), search.clone()));
    }
}

fn note_enabled(cache: &Arc<RepoCache>) {
    if cache.config().search.is_enabled() {
        cache
            .search_index()
            .inner
            .was_enabled
            .store(true, Ordering::Relaxed);
    }
}

/// Queues a reconciliation of every enabled, ready repository plus stale cleanup.
pub(crate) fn schedule_full(cache: &Arc<RepoCache>) {
    note_enabled(cache);
    spawn_worker_if_needed(cache, |search| search.enqueue_full());
}

/// Queues work for one canonical URL (update when ready, removal when gone/disabled).
pub(crate) fn schedule_repo(cache: &Arc<RepoCache>, url: &str) {
    note_enabled(cache);
    let url = url.to_owned();
    spawn_worker_if_needed(cache, |search| search.enqueue_repo(url));
}

async fn worker(cache: Arc<RepoCache>, search: Search) {
    loop {
        let work = {
            let mut q = search.inner.queue.lock().unwrap();
            if q.full {
                q.full = false;
                q.pending.clear();
                Some(Work::Full)
            } else if let Some(url) = q.pending.pop_first() {
                Some(Work::Repo(url))
            } else {
                q.running = false;
                search.inner.idle.send_replace(true);
                return;
            }
        };
        match work {
            Some(Work::Full) => reconcile_all(&cache).await,
            Some(Work::Repo(url)) => reconcile_repo(&cache, &url).await,
            None => return,
        }
    }
}

struct RepoItem {
    url: String,
    path: PathBuf,
    _guard: OwnedRwLockReadGuard<()>,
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
    spawn_worker_if_needed(cache, |search| search.enqueue_full());
    cache.search_index().wait_idle().await;
}

async fn reconcile_all(cache: &Arc<RepoCache>) {
    let cfg = cache.config();
    let search = cache.search_index().clone();
    if !cfg.search.is_enabled() {
        cleanup_disabled(cache).await;
        return;
    }
    search.inner.was_enabled.store(true, Ordering::Relaxed);
    let enabled = enabled_repos(&cfg);
    let mut keep = BTreeSet::new();
    let mut items = Vec::new();
    for url in enabled {
        let path = cache.path(&url);
        if !path.exists() {
            continue;
        }
        keep.insert(url.clone());
        let Ok(cred) = authorize(&cfg, None, &url) else {
            continue;
        };
        if cache.readiness(&url, cred) != Readiness::Ready {
            continue;
        }
        let guard = cache.lock(&url).read_owned().await;
        if path.exists() {
            items.push(RepoItem {
                url,
                path,
                _guard: guard,
            });
        }
    }
    let indexed = list_indexed(&search).await;
    for url in indexed {
        if !keep.contains(&url) {
            delete_index_repo(&search, &url).await;
        }
    }
    for item in items {
        update_item(&search, item).await;
    }
}

async fn reconcile_repo(cache: &Arc<RepoCache>, url: &str) {
    let cfg = cache.config();
    let search = cache.search_index().clone();
    if !cfg.search.is_enabled() {
        cleanup_disabled(cache).await;
        return;
    }
    search.inner.was_enabled.store(true, Ordering::Relaxed);
    let enabled = enabled_repos(&cfg);
    let path = cache.path(url);
    if !enabled.contains(url) || !path.exists() {
        delete_index_repo(&search, url).await;
        return;
    }
    let Ok(cred) = authorize(&cfg, None, url) else {
        return;
    };
    if cache.readiness(url, cred) != Readiness::Ready {
        return;
    }
    let guard = cache.lock(url).read_owned().await;
    if !path.exists() {
        drop(guard);
        delete_index_repo(&search, url).await;
        return;
    }
    update_item(
        &search,
        RepoItem {
            url: url.to_owned(),
            path,
            _guard: guard,
        },
    )
    .await;
}

async fn cleanup_disabled(cache: &Arc<RepoCache>) {
    let search = cache.search_index().clone();
    if !search.inner.was_enabled.swap(false, Ordering::Relaxed) {
        return;
    }
    let indexed = list_indexed(&search).await;
    for url in indexed {
        delete_index_repo(&search, &url).await;
    }
}

/// Runs writer work on the single engine slot, first reopening an unsettled writer to check the
/// persisted marker, and publishes the resulting snapshot on success.
fn run_engine<T>(
    search: &Search,
    f: impl FnOnce(&mut Engine, &Search) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = search
        .inner
        .engine
        .lock()
        .map_err(|_| "search engine lock poisoned".to_owned())?;
    if guard.as_ref().is_some_and(|engine| engine.is_unsettled()) {
        // The last commit or reload outcome is unclear: reopen to verify the persisted marker
        // before computing the next diff, keeping the old read snapshot until this succeeds.
        *guard = None;
    }
    if guard.is_none() {
        let engine = Engine::open_or_create(search.root())?;
        search.publish(engine.snapshot());
        *guard = Some(engine);
    }
    let engine = guard.as_mut().unwrap();
    let out = f(engine, search);
    if out.is_ok() {
        search.publish(engine.snapshot());
    }
    out
}

async fn list_indexed(search: &Search) -> Vec<String> {
    if !search.root().join("meta.json").exists() {
        return Vec::new();
    }
    let search = search.clone();
    let res = tokio::task::spawn_blocking(move || {
        run_engine(&search, |engine, _| engine.indexed_repos())
    })
    .await;
    match res {
        Ok(Ok(urls)) => urls,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "search index listing failed");
            Vec::new()
        }
        Err(e) => {
            tracing::warn!(error = %e, "search index listing task failed");
            Vec::new()
        }
    }
}

async fn delete_index_repo(search: &Search, url: &str) {
    if !search.root().join("meta.json").exists() {
        return;
    }
    let search = search.clone();
    let target = url.to_owned();
    let res = tokio::task::spawn_blocking(move || {
        run_engine(&search, |engine, _| engine.delete_repo(&target))
    })
    .await;
    match res {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(url, error = %e, "search index removal failed"),
        Err(e) => tracing::warn!(url, error = %e, "search index removal task failed"),
    }
}

async fn update_item(search: &Search, item: RepoItem) {
    let url = item.url.clone();
    let search = search.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = item._guard;
        run_engine(&search, |engine, _| {
            let head =
                index::local_head(&item.path).map_err(|e| format!("resolve local HEAD: {e}"))?;
            let _ = engine.update_repo(&item.url, &item.path, head)?;
            Ok(())
        })
    })
    .await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(url = %url, error = %e, "search index update failed"),
        Err(e) => tracing::warn!(url = %url, error = %e, "search index update task failed"),
    }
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
    requested: SearchMode,
    auto_primary: SearchMode,
    token_matcher: QueryMatcher,
    definition_matcher: QueryMatcher,
    words_matcher: QueryMatcher,
    literal_matcher: Option<LiteralQuery>,
    lang: Option<String>,
    path_prefix: Option<String>,
    prefer_tests: Option<bool>,
    k: usize,
}

impl Prepared {
    fn initial_route(&self) -> SearchMode {
        if self.requested == SearchMode::Auto {
            self.auto_primary
        } else {
            self.requested
        }
    }
}

fn definition_matcher(query: &str) -> QueryMatcher {
    let (name, owner) = text::definition_query(query).unwrap_or_else(|| (String::new(), None));
    QueryMatcher::Definition(DefinitionQuery {
        name_folded: name.to_lowercase(),
        name_exact: name,
        owner_folded: owner.as_ref().map(|o| o.to_lowercase()),
        owner_exact: owner,
    })
}

fn matching_glossary_concepts(
    query: &str,
    glossary: &BTreeMap<String, Vec<String>>,
) -> Vec<Vec<String>> {
    let query_terms: BTreeSet<String> = text::word_terms(query).into_iter().collect();
    let mut out = Vec::new();
    for (main, aliases) in glossary {
        let mut matches = false;
        for variant in std::iter::once(main).chain(aliases.iter()) {
            let tokens = text::word_terms(variant);
            if !tokens.is_empty() && tokens.iter().all(|t| query_terms.contains(t)) {
                matches = true;
                break;
            }
        }
        if !matches {
            continue;
        }
        let mut terms = Vec::new();
        let mut seen = BTreeSet::new();
        for variant in std::iter::once(main).chain(aliases.iter()) {
            for token in text::word_terms(variant) {
                if seen.insert(token.clone()) {
                    terms.push(token);
                }
            }
        }
        if !terms.is_empty() {
            out.push(terms);
        }
    }
    out
}

fn words_matcher(query: &str, glossary: &BTreeMap<String, Vec<String>>) -> QueryMatcher {
    let concepts = text::word_terms(query)
        .into_iter()
        .map(|term| vec![term])
        .collect();
    QueryMatcher::Words(WordsQuery {
        concepts,
        glossary_concepts: matching_glossary_concepts(query, glossary),
        phrase: text::phrase_tokens(query),
    })
}

/// `auto` picks the first concrete route from the query shape alone.
fn auto_primary(query: &str) -> SearchMode {
    let q = query.trim();
    if text::definition_query(q).is_some() && (q.contains('.') || q.contains("::")) {
        return SearchMode::Definition;
    }
    if !q.is_empty()
        && !q.chars().any(char::is_whitespace)
        && q.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && q.chars()
            .any(|c| c == '_' || c.is_ascii_digit() || c.is_ascii_uppercase())
    {
        return SearchMode::Token;
    }
    SearchMode::Words
}

fn literal_query(query: &str) -> Result<LiteralQuery, gitfar_proto::ErrorBody> {
    let terms = text::literal_terms(query);
    if terms.required.is_empty() {
        let hint = if terms.single_word {
            "literal mode needs a word bounded inside the query; use mode=token for a complete \
             word, enable trigrams (tri), or use single-repo grep -F"
        } else {
            "literal mode needs a full word bounded inside the query; enable trigrams (tri) or \
             use single-repo grep -F"
        };
        return Err(invalid(hint));
    }
    Ok(LiteralQuery {
        text: query.to_owned(),
        required: terms.required,
        boost: terms.boost,
    })
}

fn prepare(req: &SearchRequest, cfg: &Config) -> Result<Prepared, gitfar_proto::ErrorBody> {
    req.validate().map_err(invalid)?;
    let path_prefix = match &req.path_prefix {
        Some(raw) => Some(normalize_path_prefix(raw).map_err(invalid)?),
        None => None,
    };
    let lang = req.lang.as_ref().map(|l| l.trim().to_ascii_lowercase());
    // Default preference is implementation; callers may ask for tests.
    let prefer_tests = Some(matches!(req.prefer, Some(SearchPrefer::Tests)));
    let requested = req.mode();
    let primary = if requested == SearchMode::Auto {
        auto_primary(&req.query)
    } else {
        requested
    };
    let literal_matcher = if requested == SearchMode::Literal {
        Some(literal_query(&req.query)?)
    } else {
        None
    };
    Ok(Prepared {
        requested,
        auto_primary: primary,
        token_matcher: QueryMatcher::Token {
            tokens: text::query_tokens(&req.query),
        },
        definition_matcher: definition_matcher(&req.query),
        words_matcher: words_matcher(&req.query, &cfg.search.glossary),
        literal_matcher,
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
    let prepared = prepare(&req, &cfg)?;
    let route = prepared.initial_route();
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

    let explicit = req.repos.is_some();
    let mut items = Vec::new();
    for url in &targets {
        let cred = authorize(&cfg, scope, url).ok().flatten();
        match cache.readiness(url, cred) {
            Readiness::Ready => {
                let guard = cache.lock(url).read_owned().await;
                let path = cache.path(url);
                if path.exists() {
                    items.push(RepoItem {
                        url: url.clone(),
                        path,
                        _guard: guard,
                    });
                }
            }
            Readiness::Invalid if explicit => {
                return Err(gitfar_proto::ErrorBody::new(
                    gitfar_proto::ErrorCode::UpstreamUnavailable,
                    format!("upstream rejected the credential for {url}"),
                ));
            }
            _ => {}
        }
    }
    if items.is_empty() {
        return Ok(empty_response(route, SearchCoverage::NotReady));
    }

    let search = cache.search_index().clone();
    let out = tokio::task::spawn_blocking(move || {
        let Some(snap) = search.snapshot() else {
            return Ok(empty_response(route, SearchCoverage::NotReady));
        };
        search_snapshot(&snap, &targets, &items, &prepared)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(out)
}

fn search_snapshot(
    snap: &Snapshot,
    targets: &[String],
    items: &[RepoItem],
    prepared: &Prepared,
) -> Result<SearchResponse, String> {
    let mut usable: BTreeMap<String, String> = BTreeMap::new();
    let mut lagging = false;
    let mut definition_incomplete = false;
    for item in items {
        let Some(st) = snap.state(&item.url)? else {
            continue;
        };
        if st.rules != text::RULES || !index::commit_readable(&item.path, &st.commit) {
            continue;
        }
        if st.syntax_fallback_files() > 0 {
            definition_incomplete = true;
        }
        let current = match index::local_head(&item.path) {
            Ok(head) => {
                let head = head.to_string();
                head == st.commit
            }
            Err(_) => false,
        };
        if !current {
            lagging = true;
        }
        usable.insert(item.url.clone(), st.commit);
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
    let mut docs = Vec::new();
    let mut glossary_only = false;
    let mut literal_truncated = false;
    let mut route = prepared.initial_route();
    if !usable.is_empty() {
        let input = |matcher: QueryMatcher| QueryInput {
            repos: usable.keys().cloned().collect(),
            matcher,
            lang: prepared.lang.clone(),
            path_prefix: prepared.path_prefix.clone(),
            prefer_tests: prepared.prefer_tests,
        };
        match prepared.requested {
            SearchMode::Auto => {
                if prepared.auto_primary == SearchMode::Words {
                    let r = snap.search(&input(prepared.words_matcher.clone()))?;
                    route = SearchMode::Words;
                    glossary_only = r.glossary_only;
                    docs = r.docs;
                } else {
                    let primary_matcher = if prepared.auto_primary == SearchMode::Definition {
                        prepared.definition_matcher.clone()
                    } else {
                        prepared.token_matcher.clone()
                    };
                    let first = snap.search(&input(primary_matcher))?;
                    if first.docs.is_empty() {
                        let second = snap.search(&input(prepared.words_matcher.clone()))?;
                        warnings.push(SearchWarning::AutoFallback);
                        route = SearchMode::Words;
                        glossary_only = second.glossary_only;
                        docs = second.docs;
                    } else {
                        route = prepared.auto_primary;
                        docs = first.docs;
                    }
                }
            }
            SearchMode::Token => {
                let r = snap.search(&input(prepared.token_matcher.clone()))?;
                route = SearchMode::Token;
                docs = r.docs;
            }
            SearchMode::Definition => {
                let r = snap.search(&input(prepared.definition_matcher.clone()))?;
                route = SearchMode::Definition;
                docs = r.docs;
            }
            SearchMode::Words => {
                let r = snap.search(&input(prepared.words_matcher.clone()))?;
                route = SearchMode::Words;
                glossary_only = r.glossary_only;
                docs = r.docs;
            }
            SearchMode::Literal => {
                let q = prepared
                    .literal_matcher
                    .clone()
                    .ok_or_else(|| "literal query missing".to_owned())?;
                let r = snap.search(&input(QueryMatcher::Literal(q)))?;
                route = SearchMode::Literal;
                docs = r.docs;
                literal_truncated = r.literal_truncated;
            }
        }
    }
    if route == SearchMode::Definition && !usable.is_empty() && definition_incomplete {
        warnings.push(SearchWarning::DefinitionCoverageIncomplete);
    }
    if glossary_only {
        warnings.push(SearchWarning::GlossaryConceptsOnly);
    }
    if literal_truncated {
        warnings.push(SearchWarning::LiteralVerificationPoolTruncated);
    }
    let mut used_chars = 0usize;
    let mut used_bytes = 0usize;
    let byte_limit = SEARCH_PLAIN_BYTE_BUDGET - DIAGNOSTICS_RESERVE_BYTES;
    for doc in docs {
        if hits.len() >= prepared.k {
            break;
        }
        let chars = doc.snippet.chars().count();
        let resolved_commit = usable.get(&doc.repo).cloned().unwrap_or_default();
        let header_bytes = doc.repo.len()
            + 1
            + doc.path.len()
            + 1
            + doc.start_line.to_string().len()
            + 1
            + doc.end_line.to_string().len()
            + 1
            + resolved_commit.len()
            + 1;
        let snippet_bytes = doc.snippet.len() + usize::from(!doc.snippet.ends_with('\n'));
        let bytes = header_bytes + snippet_bytes;
        if used_chars + chars > SEARCH_SNIPPET_BUDGET || used_bytes + bytes > byte_limit {
            if !warnings.contains(&SearchWarning::ContextBudgetTruncated) {
                warnings.push(SearchWarning::ContextBudgetTruncated);
            }
            continue;
        }
        used_chars += chars;
        used_bytes += bytes;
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
