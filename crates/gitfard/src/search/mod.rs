//! Cross-repository search: shared server entry point, index publication, side-by-side
//! generation rebuild/switch/rollback, resource limits and HTTP/MCP contract.

mod index;
mod ops;
mod syntax;
mod text;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    DefinitionQuery, Engine, LiteralQuery, OpenExisting, QueryInput, QueryMatcher, Snapshot,
    WordsQuery, WriterLimits,
};
pub use ops::{index_usage, IndexUsage};

/// Rendered plain text (hit headers, snippets and diagnostics footer) is capped at 64 KiB.
const SEARCH_PLAIN_BYTE_BUDGET: usize = 64 * 1024;
/// Reserved before snippets so routing and warning diagnostics always fit.
const DIAGNOSTICS_RESERVE_BYTES: usize = 512;

/// Root of the persistent, independent index directory (`<cache_dir>/search`). It may be a
/// symlink to one of the generation directories under `search.generations/`, never inside
/// `repos/` or the startup-wiped `tmp/`.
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
    cache_dir: PathBuf,
    engine: index::Shared,
    snapshot: ArcSwapOption<Snapshot>,
    queue: Mutex<Queue>,
    idle: watch::Sender<bool>,
    was_enabled: AtomicBool,
    runtime: Mutex<Runtime>,
    created_at: SystemTime,
}

#[derive(Default)]
struct Queue {
    full: bool,
    pending: BTreeSet<String>,
    running: bool,
}

#[derive(Default)]
struct Runtime {
    building: Option<&'static str>,
    paused_reason: Option<&'static str>,
    last_success: Option<SystemTime>,
    last_error: Option<&'static str>,
}

enum Work {
    Full,
    Repo(String),
}

/// Observable search index lifecycle exposed on the admin port.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchStatus {
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub enabled: bool,
    pub building: bool,
    pub rebuild_reason: Option<&'static str>,
    pub queue_depth: usize,
    pub running: bool,
    pub indexed_repos: usize,
    pub lagging_repos: usize,
    pub last_success_unix: Option<u64>,
    pub publish_lag_seconds: f64,
    pub rules: &'static str,
    pub generation: Option<String>,
    pub rollback_available: bool,
    pub index_bytes: IndexUsage,
    /// Excluded file counts by reason in the current reader view.
    pub excluded: BTreeMap<String, u64>,
}

/// One candidate segment identity used by the offline evaluation observation path. No scores or
/// authorization state are exposed; this is not part of the HTTP or MCP contract.
#[cfg(feature = "search-eval")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct ObservedCandidate {
    pub repo: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub symbol: Option<String>,
    pub is_test: bool,
}

/// Result of one offline evaluation query: the ordinary client response plus the pre-rerank
/// candidate list observed under the same authorization, filters and budgets.
#[cfg(feature = "search-eval")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchObservation {
    pub response: SearchResponse,
    pub pre_rerank: Vec<ObservedCandidate>,
    pub literal_verified: usize,
}

/// Offline evaluation view of the active index and configured coverage. Aggregates only; never
/// served on HTTP or MCP.
#[cfg(feature = "search-eval")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct IndexEvaluationSummary {
    pub state: String,
    pub reason: Option<String>,
    pub active_rules: String,
    pub has_trigrams: bool,
    pub configured_repos: usize,
    pub indexed_repos: usize,
    pub ready_repos: usize,
    pub lagging_repos: usize,
    pub not_ready_repos: usize,
    pub files: u64,
    pub segments: u64,
    pub bytes: u64,
    pub syntax_fallback_files: u64,
    pub skipped: BTreeMap<String, u64>,
    pub publish_lag_seconds: f64,
    pub generation: Option<String>,
    pub rollback_available: bool,
    pub index_bytes: IndexUsage,
}

impl Search {
    pub fn new(root: PathBuf) -> Search {
        let cache_dir = root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        ops::recover(&cache_dir);
        let (idle, _) = watch::channel(true);
        Search {
            inner: Arc::new(SearchInner {
                root,
                cache_dir,
                engine: index::Shared::default(),
                snapshot: ArcSwapOption::empty(),
                queue: Mutex::new(Queue::default()),
                idle,
                was_enabled: AtomicBool::new(false),
                runtime: Mutex::default(),
                created_at: SystemTime::now(),
            }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    fn cache_dir(&self) -> &Path {
        &self.inner.cache_dir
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

    pub fn queue_depth(&self) -> usize {
        let q = self.inner.queue.lock().unwrap();
        q.pending.len() + usize::from(q.full)
    }

    fn enqueue_full(&self) -> bool {
        let mut q = self.inner.queue.lock().unwrap();
        q.full = true;
        q.pending.clear();
        if q.running {
            return false;
        }
        q.running = true;
        self.inner.idle.send_replace(false);
        true
    }

    /// Adds one repo job, deduplicating repeated URLs and coalescing beyond `limit` into one
    /// full reconciliation so the queue depth stays bounded.
    fn enqueue_repo(&self, url: String, limit: usize) -> bool {
        let mut q = self.inner.queue.lock().unwrap();
        if !q.full {
            q.pending.insert(url);
            if q.pending.len() > limit.max(1) {
                q.full = true;
                q.pending.clear();
            }
        }
        if q.running {
            return false;
        }
        q.running = true;
        self.inner.idle.send_replace(false);
        true
    }

    fn set_building(&self, reason: Option<&'static str>) {
        self.inner.runtime.lock().unwrap().building = reason;
    }

    fn set_paused(&self, reason: Option<&'static str>) {
        let mut rt = self.inner.runtime.lock().unwrap();
        if rt.paused_reason != reason {
            match reason {
                Some(r) => tracing::warn!(reason = r, "search index writes paused"),
                None => tracing::info!("search index writes resumed"),
            }
        }
        rt.paused_reason = reason;
    }

    fn note_published(&self, changed: bool) {
        let mut rt = self.inner.runtime.lock().unwrap();
        if changed {
            rt.last_success = Some(SystemTime::now());
        }
        rt.last_error = None;
        drop(rt);
        METRICS
            .search_publishes
            .get_or_create(&vec![("result", "ok".to_owned())])
            .inc();
    }

    fn note_error(&self, code: &'static str) {
        self.inner.runtime.lock().unwrap().last_error = Some(code);
        METRICS
            .search_publishes
            .get_or_create(&vec![("result", "error".to_owned())])
            .inc();
    }

    /// Synchronous admin status computation; callers on the async path wrap it in
    /// `spawn_blocking` because it walks index directories and reads Git heads.
    pub fn status(&self, cache: &Arc<RepoCache>) -> SearchStatus {
        self.status_inner(cache, None).0
    }

    /// Status plus the per-target classification from the same scan, reused by `eval_summary`
    /// when its rule view matches the configured one.
    fn status_inner(
        &self,
        cache: &Arc<RepoCache>,
        supplied_summary: Option<&index::IndexSummary>,
    ) -> (SearchStatus, BTreeMap<String, RepoIndexState>, bool) {
        let cfg = cache.config();
        let expected_rules = text::rules(cfg.search.trigrams);
        let enabled = cfg.search.is_enabled();
        let snap = self.snapshot();
        let (queue_depth, running) = {
            let q = self.inner.queue.lock().unwrap();
            (q.pending.len() + usize::from(q.full), q.running)
        };
        let rt = self.inner.runtime.lock().unwrap();
        let building_reason = rt.building;
        let paused_reason = rt
            .paused_reason
            .or_else(|| (enabled && cache.disk_low()).then_some("low_disk"));
        let last_error = rt.last_error;
        let runtime_success = rt.last_success;
        drop(rt);

        let index_bytes = ops::index_usage(self.cache_dir());
        let generation = ops::current_generation(self.cache_dir());
        let rollback_available = ops::rollback_available(self.cache_dir());

        let mut indexed_repos = 0usize;
        let mut lagging_repos = 0usize;
        let mut excluded = BTreeMap::new();
        let mut target_states = BTreeMap::new();
        let mut all_targets_ready = false;
        if enabled {
            let targets = enabled_repos(&cfg);
            let has_snapshot = snap.is_some() || supplied_summary.is_some();
            if has_snapshot {
                let computed = if supplied_summary.is_none() {
                    snap.as_ref().map(|snap| snap.summary())
                } else {
                    None
                };
                let summary = supplied_summary
                    .or_else(|| computed.as_ref().and_then(|res| res.as_ref().ok()));
                match summary {
                    Some(summary) => {
                        excluded = summary.skipped.clone();
                        let states = &summary.repo_states;
                        indexed_repos = states.len();
                        let mut ready_all = true;
                        for url in &targets {
                            let cred = authorize(&cfg, None, url).ok().flatten();
                            let path = cache.path(url);
                            let ready =
                                path.exists() && cache.readiness(url, cred) == Readiness::Ready;
                            let view = if ready {
                                inspect_repo_index_state(&path, states.get(url), expected_rules)
                            } else {
                                ready_all = false;
                                RepoIndexState::Unavailable
                            };
                            if view != RepoIndexState::Current {
                                lagging_repos += 1;
                            }
                            target_states.insert(url.clone(), view);
                        }
                        all_targets_ready = ready_all;
                        for url in states.keys() {
                            if !targets.contains(url) {
                                lagging_repos += 1;
                            }
                        }
                    }
                    None => {
                        lagging_repos = targets.len().max(1);
                    }
                }
            }
        }

        let snap_missing = snap.is_none() && supplied_summary.is_none();
        let state = if !enabled {
            "disabled"
        } else if paused_reason.is_some() {
            "paused"
        } else if building_reason.is_some() || snap_missing {
            "building"
        } else if lagging_repos > 0 || last_error.is_some() {
            "lagging"
        } else {
            "ready"
        };
        let last_success = runtime_success.or_else(|| {
            std::fs::metadata(self.inner.root.join("meta.json"))
                .and_then(|m| m.modified())
                .ok()
        });
        let last_success_unix = last_success
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let publish_lag_seconds = if matches!(state, "ready" | "disabled") {
            0.0
        } else {
            let since = last_success.unwrap_or(self.inner.created_at);
            SystemTime::now()
                .duration_since(since)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        };
        let status = SearchStatus {
            state,
            reason: paused_reason,
            enabled,
            building: building_reason.is_some(),
            rebuild_reason: building_reason,
            queue_depth,
            running,
            indexed_repos,
            lagging_repos,
            last_success_unix,
            publish_lag_seconds,
            rules: expected_rules,
            generation,
            rollback_available,
            index_bytes,
            excluded,
        };
        (status, target_states, all_targets_ready)
    }
}

#[cfg(feature = "search-eval")]
impl Search {
    /// Offline evaluation summary of the active snapshot and configured repository readiness.
    pub fn eval_summary(&self, cache: &Arc<RepoCache>) -> Result<IndexEvaluationSummary, String> {
        let cfg = cache.config();
        let snap = self
            .snapshot()
            .ok_or_else(|| "no active search snapshot".to_owned())?;
        let summary = snap.summary()?;
        let active_rules = text::rules(snap.has_trigrams()).to_owned();
        let expected_rules = text::rules(cfg.search.trigrams);
        let (status, target_states, all_targets_ready) = self.status_inner(cache, Some(&summary));
        let configured = enabled_repos(&cfg);
        let mut files = 0u64;
        let mut segments = 0u64;
        let mut bytes = 0u64;
        let mut syntax_fallback_files = 0u64;
        for st in summary.repo_states.values() {
            files += st.stats.files();
            segments += st.stats.segments();
            bytes += st.stats.bytes();
            syntax_fallback_files += st.stats.syntax_fallback_files();
        }
        let reuse_scan = all_targets_ready && active_rules == expected_rules;
        let mut ready_repos = 0usize;
        let mut lagging_repos = 0usize;
        let mut not_ready_repos = 0usize;
        for url in &configured {
            let view = if reuse_scan {
                target_states
                    .get(url)
                    .copied()
                    .unwrap_or(RepoIndexState::Unavailable)
            } else {
                inspect_repo_index_state(
                    &cache.path(url),
                    summary.repo_states.get(url),
                    &active_rules,
                )
            };
            match view {
                RepoIndexState::Current => ready_repos += 1,
                RepoIndexState::Lagging => lagging_repos += 1,
                RepoIndexState::Unavailable => not_ready_repos += 1,
            }
        }
        Ok(IndexEvaluationSummary {
            state: status.state.to_owned(),
            reason: status.reason.map(str::to_owned),
            active_rules,
            has_trigrams: snap.has_trigrams(),
            configured_repos: configured.len(),
            indexed_repos: summary.repo_states.len(),
            ready_repos,
            lagging_repos,
            not_ready_repos,
            files,
            segments,
            bytes,
            syntax_fallback_files,
            skipped: summary.skipped,
            publish_lag_seconds: status.publish_lag_seconds,
            generation: status.generation,
            rollback_available: status.rollback_available,
            index_bytes: status.index_bytes,
        })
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
    let limit = cache.config().search.queue_limit;
    spawn_worker_if_needed(cache, |search| search.enqueue_repo(url.clone(), limit));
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

fn writer_limits(cfg: &Config) -> WriterLimits {
    WriterLimits {
        threads: cfg.search.index_threads,
        memory: cfg.search.writer_memory,
    }
}

fn same_commit(head: gix::ObjectId, commit: &str) -> bool {
    gix::ObjectId::from_hex(commit.as_bytes()).is_ok_and(|id| head == id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepoIndexState {
    /// The indexed commit is readable and local HEAD still points at it.
    Current,
    /// The indexed commit is readable but local HEAD has moved on.
    Lagging,
    /// No matching marker, or the indexed commit cannot be read locally.
    Unavailable,
}

/// Judges a repo's indexed marker against local Git state. A matching local HEAD proves the
/// indexed commit is readable in the same single open; only a moved or unreadable HEAD needs a
/// second check of the indexed commit itself.
fn inspect_repo_index_state(
    path: &Path,
    state: Option<&index::RepoState>,
    expected_rules: &str,
) -> RepoIndexState {
    let Some(st) = state else {
        return RepoIndexState::Unavailable;
    };
    if st.rules != expected_rules {
        return RepoIndexState::Unavailable;
    }
    let readable_head = index::local_head(path);
    if let Ok(head) = &readable_head {
        if same_commit(*head, &st.commit) {
            return RepoIndexState::Current;
        }
    }
    if index::commit_readable(path, &st.commit) {
        RepoIndexState::Lagging
    } else {
        RepoIndexState::Unavailable
    }
}

fn enabled_keep(cache: &Arc<RepoCache>, cfg: &Config) -> BTreeSet<String> {
    enabled_repos(cfg)
        .into_iter()
        .filter(|url| cache.path(url).exists())
        .collect()
}

/// One enabled, locally ready repository without its read lock held.
struct ReadyRepo {
    url: String,
    path: PathBuf,
}

/// Enabled ready repos with existing cache paths, in canonical URL order.
async fn collect_ready_repos(cache: &Arc<RepoCache>, cfg: &Config) -> Vec<ReadyRepo> {
    let mut repos = Vec::new();
    for url in enabled_repos(cfg) {
        let path = cache.path(&url);
        if !path.exists() {
            continue;
        }
        let Ok(cred) = authorize(cfg, None, &url) else {
            continue;
        };
        if cache.readiness(&url, cred) != Readiness::Ready {
            continue;
        }
        repos.push(ReadyRepo { url, path });
    }
    repos
}

/// Checks whether index writes may proceed right now, recording and logging the low-disk reason.
fn check_paused(cache: &Arc<RepoCache>, search: &Search) -> bool {
    if cache.disk_low() {
        search.set_paused(Some("low_disk"));
        true
    } else {
        search.set_paused(None);
        false
    }
}

enum Compat {
    Compatible,
    Missing,
    NeedsRebuild(&'static str),
    Error(String),
}

/// Inspects the active index without discarding it: incompatible schema or rule markers for a
/// currently enabled repo require a side-by-side rebuild.
async fn check_compat(cache: &Arc<RepoCache>, search: &Search) -> Compat {
    let cfg = cache.config();
    let limits = writer_limits(&cfg);
    let keep = enabled_keep(cache, &cfg);
    let expected_rules = text::rules(cfg.search.trigrams);
    let want_trigrams = cfg.search.trigrams;
    let search = search.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Compat, String> {
        let mut guard = search
            .inner
            .engine
            .lock()
            .map_err(|_| "search engine lock poisoned".to_owned())?;
        if guard.as_ref().is_some_and(|engine| engine.is_unsettled()) {
            *guard = None;
        }
        if let Some(engine) = guard.as_ref() {
            let states = engine.repo_states()?;
            if states
                .iter()
                .any(|(url, st)| keep.contains(url) && st.rules != expected_rules)
            {
                return Ok(Compat::NeedsRebuild("rules"));
            }
            if engine.has_trigrams() != want_trigrams {
                return Ok(Compat::NeedsRebuild("schema"));
            }
            return Ok(Compat::Compatible);
        }
        match Engine::open_existing(search.root(), limits)? {
            OpenExisting::Missing => Ok(Compat::Missing),
            OpenExisting::Incompatible => Ok(Compat::NeedsRebuild("schema")),
            OpenExisting::Ready(engine) => {
                let states = engine.repo_states()?;
                if states
                    .iter()
                    .any(|(url, st)| keep.contains(url) && st.rules != expected_rules)
                {
                    return Ok(Compat::NeedsRebuild("rules"));
                }
                if engine.has_trigrams() != want_trigrams {
                    return Ok(Compat::NeedsRebuild("schema"));
                }
                search.publish(engine.snapshot());
                *guard = Some(*engine);
                Ok(Compat::Compatible)
            }
        }
    })
    .await;
    match res {
        Ok(Ok(compat)) => compat,
        Ok(Err(e)) => Compat::Error(e),
        Err(e) => Compat::Error(e.to_string()),
    }
}

async fn reconcile_all(cache: &Arc<RepoCache>) {
    let search = cache.search_index().clone();
    let cfg = cache.config();
    if !cfg.search.is_enabled() {
        cleanup_disabled(cache).await;
        return;
    }
    search.inner.was_enabled.store(true, Ordering::Relaxed);
    if check_paused(cache, &search) {
        return;
    }
    match check_compat(cache, &search).await {
        Compat::NeedsRebuild(reason) => {
            if collect_ready_repos(cache, &cfg).await.is_empty() {
                search.note_error("no_ready_repos");
                return;
            }
            rebuild_index(cache, &search, reason).await;
            return;
        }
        Compat::Missing => {
            if collect_ready_repos(cache, &cfg).await.is_empty() {
                return;
            }
            rebuild_index(cache, &search, "initial").await;
            return;
        }
        Compat::Error(e) => {
            tracing::warn!(error = %e, "search index open failed");
            search.note_error("index_open_failed");
            return;
        }
        Compat::Compatible => {}
    }

    let cfg = cache.config();
    let limits = writer_limits(&cfg);
    let keep = enabled_keep(cache, &cfg);
    let repos = collect_ready_repos(cache, &cfg).await;
    let mut changed = false;
    let mut failed = false;
    let mut paused = false;
    for url in list_indexed(&search, limits).await {
        if keep.contains(&url) {
            continue;
        }
        if cache.disk_low() {
            search.set_paused(Some("low_disk"));
            paused = true;
            break;
        }
        match delete_index_repo(&search, limits, &url).await {
            Ok(c) => changed |= c,
            Err(e) => {
                failed = true;
                tracing::warn!(url, error = %e, "search index removal failed");
            }
        }
    }
    if !paused {
        for repo in repos {
            if cache.disk_low() {
                search.set_paused(Some("low_disk"));
                paused = true;
                break;
            }
            let url = repo.url.clone();
            match update_ready_repo(cache, &search, limits, repo).await {
                Ok(c) => changed |= c,
                Err(e) => {
                    failed = true;
                    tracing::warn!(url, error = %e, "search index update failed");
                }
            }
        }
    }
    if paused {
        search.note_error("paused_low_disk");
    } else if failed {
        search.note_error("update_failed");
    } else {
        search.note_published(changed);
    }
}

async fn reconcile_repo(cache: &Arc<RepoCache>, url: &str) {
    let search = cache.search_index().clone();
    let cfg = cache.config();
    if !cfg.search.is_enabled() {
        cleanup_disabled(cache).await;
        return;
    }
    search.inner.was_enabled.store(true, Ordering::Relaxed);
    if check_paused(cache, &search) {
        return;
    }
    match check_compat(cache, &search).await {
        Compat::NeedsRebuild(reason) => {
            if collect_ready_repos(cache, &cfg).await.is_empty() {
                search.note_error("no_ready_repos");
                return;
            }
            rebuild_index(cache, &search, reason).await;
            return;
        }
        Compat::Missing => {
            if collect_ready_repos(cache, &cfg).await.is_empty() {
                return;
            }
            rebuild_index(cache, &search, "initial").await;
            return;
        }
        Compat::Error(e) => {
            tracing::warn!(error = %e, "search index open failed");
            search.note_error("index_open_failed");
            return;
        }
        Compat::Compatible => {}
    }

    let cfg = cache.config();
    let limits = writer_limits(&cfg);
    let enabled = enabled_repos(&cfg);
    let path = cache.path(url);
    if !enabled.contains(url) || !path.exists() {
        if cache.disk_low() {
            search.set_paused(Some("low_disk"));
            search.note_error("paused_low_disk");
            return;
        }
        match delete_index_repo(&search, limits, url).await {
            Ok(changed) => search.note_published(changed),
            Err(e) => {
                tracing::warn!(url, error = %e, "search index removal failed");
                search.note_error("update_failed");
            }
        }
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
        if cache.disk_low() {
            search.set_paused(Some("low_disk"));
            search.note_error("paused_low_disk");
            return;
        }
        match delete_index_repo(&search, limits, url).await {
            Ok(changed) => search.note_published(changed),
            Err(e) => {
                tracing::warn!(url, error = %e, "search index removal failed");
                search.note_error("update_failed");
            }
        }
        return;
    }
    if cache.disk_low() {
        search.set_paused(Some("low_disk"));
        search.note_error("paused_low_disk");
        return;
    }
    match update_item(
        cache,
        &search,
        limits,
        RepoItem {
            url: url.to_owned(),
            path,
            _guard: guard,
        },
    )
    .await
    {
        Ok(changed) => search.note_published(changed),
        Err(e) => {
            tracing::warn!(url, error = %e, "search index update failed");
            search.note_error("update_failed");
        }
    }
}

async fn cleanup_disabled(cache: &Arc<RepoCache>) {
    let search = cache.search_index().clone();
    if !search.inner.was_enabled.load(Ordering::Relaxed) {
        return;
    }
    if cache.disk_low() {
        search.set_paused(Some("low_disk"));
        return;
    }
    search.inner.was_enabled.store(false, Ordering::Relaxed);
    let limits = writer_limits(&cache.config());
    for url in list_indexed(&search, limits).await {
        let _ = delete_index_repo(&search, limits, &url).await;
    }
    search.note_published(true);
}

/// Runs writer work on the single engine slot, first reopening an unsettled writer to check the
/// persisted marker, and publishes the resulting snapshot on success.
fn run_engine<T>(
    search: &Search,
    limits: WriterLimits,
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
        match Engine::open_existing(search.root(), limits)? {
            OpenExisting::Ready(engine) => {
                search.publish(engine.snapshot());
                *guard = Some(*engine);
            }
            OpenExisting::Missing => return Err("search index is missing".to_owned()),
            OpenExisting::Incompatible => {
                return Err("search index schema is incompatible".to_owned())
            }
        }
    }
    let engine = guard.as_mut().unwrap();
    let out = f(engine, search);
    if out.is_ok() {
        search.publish(engine.snapshot());
    }
    out
}

async fn list_indexed(search: &Search, limits: WriterLimits) -> Vec<String> {
    if !search.root().join("meta.json").exists() {
        return Vec::new();
    }
    let search = search.clone();
    let res = tokio::task::spawn_blocking(move || {
        run_engine(&search, limits, |engine, _| engine.indexed_repos())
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

async fn delete_index_repo(
    search: &Search,
    limits: WriterLimits,
    url: &str,
) -> Result<bool, String> {
    if !search.root().join("meta.json").exists() {
        return Ok(false);
    }
    let search = search.clone();
    let target = url.to_owned();
    let res = tokio::task::spawn_blocking(move || {
        run_engine(&search, limits, |engine, _| engine.delete_repo(&target))
    })
    .await;
    res.map_err(|e| e.to_string())?
}

/// Takes one repo's read lock just for its local head read and index update, then releases it
/// before moving on to the next repo.
async fn update_ready_repo(
    cache: &Arc<RepoCache>,
    search: &Search,
    limits: WriterLimits,
    repo: ReadyRepo,
) -> Result<bool, String> {
    let guard = cache.lock(&repo.url).read_owned().await;
    if !repo.path.exists() {
        return Ok(false);
    }
    update_item(
        cache,
        search,
        limits,
        RepoItem {
            url: repo.url,
            path: repo.path,
            _guard: guard,
        },
    )
    .await
}

async fn update_item(
    cache: &Arc<RepoCache>,
    search: &Search,
    limits: WriterLimits,
    item: RepoItem,
) -> Result<bool, String> {
    let url = item.url.clone();
    let search = search.clone();
    let cache = cache.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = item._guard;
        run_engine(&search, limits, |engine, _| {
            if cache.disk_low() {
                return Err("paused: free disk below disk_min_free".to_owned());
            }
            let head =
                index::local_head(&item.path).map_err(|e| format!("resolve local HEAD: {e}"))?;
            engine.update_repo(&item.url, &item.path, head)
        })
    })
    .await;
    match res {
        Ok(Ok(changed)) => Ok(changed),
        Ok(Err(e)) => {
            tracing::warn!(url = %url, error = %e, "search index update failed");
            Err(e)
        }
        Err(e) => {
            tracing::warn!(url = %url, error = %e, "search index update task failed");
            Err(e.to_string())
        }
    }
}

enum RebuildError {
    Paused,
    Other(String),
}

type RebuildMarkers = (BTreeMap<String, index::RepoState>, Vec<index::SampleChunk>);

impl From<String> for RebuildError {
    fn from(e: String) -> Self {
        RebuildError::Other(e)
    }
}

impl From<std::io::Error> for RebuildError {
    fn from(e: std::io::Error) -> Self {
        RebuildError::Other(e.to_string())
    }
}

async fn rebuild_index(cache: &Arc<RepoCache>, search: &Search, reason: &'static str) -> bool {
    search.set_building(Some(reason));
    let result = rebuild_inner(cache, search).await;
    search.set_building(None);
    let outcome = match &result {
        Ok(()) => {
            search.set_paused(None);
            search.note_published(true);
            tracing::info!(reason, "search index rebuild published");
            "ok"
        }
        Err(RebuildError::Paused) => {
            search.set_paused(Some("low_disk"));
            search.note_error("paused_low_disk");
            tracing::warn!(
                reason,
                "search index rebuild paused: free disk below disk_min_free"
            );
            "error"
        }
        Err(RebuildError::Other(e)) => {
            search.note_error("rebuild_failed");
            tracing::warn!(reason, error = %e, "search index rebuild failed; keeping active directory");
            "error"
        }
    };
    METRICS
        .search_rebuilds
        .get_or_create(&vec![("result", outcome.to_owned())])
        .inc();
    result.is_ok()
}

async fn rebuild_inner(cache: &Arc<RepoCache>, search: &Search) -> Result<(), RebuildError> {
    let cache_dir = search.cache_dir().to_path_buf();
    let build_dir = ops::create_build_dir(&cache_dir)?;
    let limits = writer_limits(&cache.config());
    // Keep serving the old reader view while the replacement is built. Drop the old writer first
    // so only one writer memory budget is live at a time.
    {
        let mut guard = search
            .inner
            .engine
            .lock()
            .map_err(|_| RebuildError::Other("search engine lock poisoned".to_owned()))?;
        drop(guard.take());
        if search.snapshot().is_none() {
            match index::snapshot_existing(search.root()) {
                Ok(Some(snap)) => search.publish(snap),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "cannot open old search snapshot during rebuild")
                }
            }
        }
    }
    let create_dir = build_dir.clone();
    let trigrams = cache.config().search.trigrams;
    let build_rules = text::rules(trigrams);
    let engine =
        match tokio::task::spawn_blocking(move || Engine::create_at(&create_dir, limits, trigrams))
            .await
        {
            Ok(Ok(engine)) => engine,
            Ok(Err(e)) => {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(e));
            }
            Err(e) => {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(e.to_string()));
            }
        };
    let slot = Arc::new(Mutex::new(Some(engine)));
    let mut validated = false;
    for _ in 0..8 {
        if cache.disk_low() {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Paused);
        }
        let cfg = cache.config();
        if !cfg.search.is_enabled() {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Other(
                "search disabled during rebuild".to_owned(),
            ));
        }
        if cfg.search.trigrams != trigrams {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Other(
                "trigram setting changed during rebuild".to_owned(),
            ));
        }
        let ready = collect_ready_repos(cache, &cfg).await;
        if ready.is_empty() {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Other(
                "no ready repositories to build".to_owned(),
            ));
        }
        // Update each repo under its own read guard, releasing it before the next repo so an
        // unrelated repo's eviction/maintenance does not wait for the whole rebuild.
        let mut present = Vec::new();
        let mut target = BTreeSet::new();
        let mut changed = false;
        for repo in ready {
            let guard = cache.lock(&repo.url).read_owned().await;
            if !repo.path.exists() {
                continue;
            }
            let url = repo.url.clone();
            let path = repo.path.clone();
            target.insert(url.clone());
            let slot2 = slot.clone();
            let cache2 = cache.clone();
            let update_url = url.clone();
            let update_path = path.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<bool, RebuildError> {
                let _guard = guard;
                if cache2.disk_low() {
                    return Err(RebuildError::Paused);
                }
                let mut guard = slot2
                    .lock()
                    .map_err(|_| RebuildError::Other("build engine lock poisoned".to_owned()))?;
                let engine = guard
                    .as_mut()
                    .ok_or_else(|| RebuildError::Other("build engine missing".to_owned()))?;
                let head = index::local_head(&update_path)?;
                Ok(engine.update_repo(&update_url, &update_path, head)?)
            })
            .await;
            match res {
                Ok(Ok(c)) => changed |= c,
                Ok(Err(e)) => {
                    ops::discard_build(&build_dir);
                    return Err(e);
                }
                Err(e) => {
                    ops::discard_build(&build_dir);
                    return Err(RebuildError::Other(e.to_string()));
                }
            }
            present.push(ReadyRepo { url, path });
        }
        if present.is_empty() {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Other(
                "no ready repositories to build".to_owned(),
            ));
        }
        let slot2 = slot.clone();
        let cache2 = cache.clone();
        let target2 = target.clone();
        let deleted = tokio::task::spawn_blocking(move || -> Result<bool, RebuildError> {
            let mut guard = slot2
                .lock()
                .map_err(|_| RebuildError::Other("build engine lock poisoned".to_owned()))?;
            let engine = guard
                .as_mut()
                .ok_or_else(|| RebuildError::Other("build engine missing".to_owned()))?;
            let mut changed = false;
            for url in engine.indexed_repos()? {
                if target2.contains(&url) {
                    continue;
                }
                if cache2.disk_low() {
                    return Err(RebuildError::Paused);
                }
                changed |= engine.delete_repo(&url)?;
            }
            Ok(changed)
        })
        .await;
        match deleted {
            Ok(Ok(c)) => changed |= c,
            Ok(Err(e)) => {
                ops::discard_build(&build_dir);
                return Err(e);
            }
            Err(e) => {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(e.to_string()));
            }
        }
        if changed {
            continue;
        }
        let slot2 = slot.clone();
        let target2 = target.clone();
        let markers =
            tokio::task::spawn_blocking(move || -> Result<Option<RebuildMarkers>, RebuildError> {
                let guard = slot2
                    .lock()
                    .map_err(|_| RebuildError::Other("build engine lock poisoned".to_owned()))?;
                let engine = guard
                    .as_ref()
                    .ok_or_else(|| RebuildError::Other("build engine missing".to_owned()))?;
                let states = engine.repo_states()?;
                if states.keys().cloned().collect::<BTreeSet<_>>() != target2 {
                    return Ok(None);
                }
                let samples = engine.snapshot().sample_chunks(16)?;
                Ok(Some((states, samples)))
            })
            .await;
        let (states, samples) = match markers {
            Ok(Ok(Some(v))) => v,
            Ok(Ok(None)) => continue,
            Ok(Err(e)) => {
                ops::discard_build(&build_dir);
                return Err(e);
            }
            Err(e) => {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(e.to_string()));
            }
        };
        let states = Arc::new(states);
        // Revalidate each repo's marker, commit readability and local head under a brief read guard.
        let mut current = true;
        for repo in &present {
            let guard = cache.lock(&repo.url).read_owned().await;
            let url = repo.url.clone();
            let path = repo.path.clone();
            let states2 = states.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<bool, RebuildError> {
                let _guard = guard;
                Ok(
                    inspect_repo_index_state(&path, states2.get(&url), build_rules)
                        == RepoIndexState::Current,
                )
            })
            .await;
            match res {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    current = false;
                    break;
                }
                Ok(Err(e)) => {
                    ops::discard_build(&build_dir);
                    return Err(e);
                }
                Err(e) => {
                    ops::discard_build(&build_dir);
                    return Err(RebuildError::Other(e.to_string()));
                }
            }
        }
        if !current {
            continue;
        }
        // Sample read-back: stored snippets must match the Git blobs at the marker commits, under
        // the read guard of the repo being read.
        for chunk in samples {
            let Some(repo) = present.iter().find(|r| r.url == chunk.repo) else {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(
                    "sample read-back from unknown repository".to_owned(),
                ));
            };
            let Some(st) = states.get(&chunk.repo) else {
                ops::discard_build(&build_dir);
                return Err(RebuildError::Other(
                    "sample read-back without repo marker".to_owned(),
                ));
            };
            let commit = st.commit.clone();
            let url = repo.url.clone();
            let path = repo.path.clone();
            let guard = cache.lock(&url).read_owned().await;
            let res = tokio::task::spawn_blocking(move || -> Result<(), RebuildError> {
                let _guard = guard;
                index::verify_sample(&path, &commit, &chunk)?;
                Ok(())
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    ops::discard_build(&build_dir);
                    return Err(e);
                }
                Err(e) => {
                    ops::discard_build(&build_dir);
                    return Err(RebuildError::Other(e.to_string()));
                }
            }
        }
        validated = true;
        break;
    }
    if !validated {
        ops::discard_build(&build_dir);
        return Err(RebuildError::Other(
            "rebuild did not converge while repositories kept changing".to_owned(),
        ));
    }
    if cache.disk_low() {
        ops::discard_build(&build_dir);
        return Err(RebuildError::Paused);
    }
    drop(slot.lock().unwrap().take());
    let switched = match ops::activate(&cache_dir, &build_dir) {
        Ok(s) => s,
        Err(e) => {
            ops::discard_build(&build_dir);
            return Err(RebuildError::Other(e));
        }
    };
    let root = search.root().to_path_buf();
    let limits = writer_limits(&cache.config());
    let opened = tokio::task::spawn_blocking(move || Engine::open_existing(&root, limits)).await;
    match opened {
        Ok(Ok(OpenExisting::Ready(engine))) => {
            search.publish(engine.snapshot());
            *search
                .inner
                .engine
                .lock()
                .map_err(|_| RebuildError::Other("search engine lock poisoned".to_owned()))? =
                Some(*engine);
            tracing::info!(
                generation = %switched.generation,
                previous = ?switched.previous,
                "search index generation switched"
            );
            Ok(())
        }
        Ok(Ok(other)) => {
            let why = match other {
                OpenExisting::Missing => "missing",
                OpenExisting::Incompatible => "incompatible",
                OpenExisting::Ready(_) => unreachable!(),
            };
            Err(RebuildError::Other(format!(
                "switched search index is {why}"
            )))
        }
        Ok(Err(e)) => Err(RebuildError::Other(e)),
        Err(e) => Err(RebuildError::Other(e.to_string())),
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
    let requested_mode = req.mode().name();
    let res = run_inner(
        config,
        cache,
        token,
        req,
        #[cfg(feature = "search-eval")]
        false,
    )
    .await;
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
    let mode = match &res {
        Ok(o) => o.response.diagnostics.route.name(),
        Err(_) => requested_mode,
    };
    let mode_labels = vec![("mode", mode.to_owned()), ("code", code.clone())];
    METRICS.search_requests.get_or_create(&mode_labels).inc();
    METRICS
        .search_duration
        .get_or_create(&mode_labels)
        .observe(elapsed.as_secs_f64());
    if let Ok(o) = &res {
        let r = &o.response;
        if r.diagnostics
            .warnings
            .contains(&SearchWarning::ContextBudgetTruncated)
        {
            METRICS
                .truncations
                .get_or_create(&vec![("reason", "context_budget_truncated".into())])
                .inc();
        }
        if r.diagnostics
            .warnings
            .contains(&SearchWarning::LiteralVerificationPoolTruncated)
        {
            METRICS.search_literal_truncated.inc();
        }
        if o.literal_verified > 0 {
            METRICS
                .search_literal_verified
                .inc_by(o.literal_verified as u64);
        }
    }
    let (route, coverage, hits) = match &res {
        Ok(o) => {
            let r = &o.response;
            (
                Some(r.diagnostics.route.name()),
                Some(coverage_name(r.diagnostics.coverage)),
                Some(r.hits.len()),
            )
        }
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
    res.map(|o| o.response)
}

/// Offline evaluation entry point: executes exactly the same authorized, validated and
/// budgeted query path as [`run`], returning the client response together with pre-rerank
/// candidate identities for offline Recall@80. No HTTP or MCP contract changes and no new
/// bypass: authorization, scope and candidate/output budgets are unchanged.
#[cfg(feature = "search-eval")]
pub async fn observe(
    config: &ConfigHandle,
    cache: &Arc<RepoCache>,
    token: &TokenCtx,
    req: SearchRequest,
) -> Result<SearchObservation, gitfar_proto::ErrorBody> {
    let outcome = run_inner(config, cache, token, req, true).await?;
    let pre_rerank = outcome
        .pre_rerank
        .into_iter()
        .map(|d| ObservedCandidate {
            repo: d.repo,
            path: d.path,
            start_line: d.start_line,
            end_line: d.end_line,
            symbol: d.symbol,
            is_test: d.is_test,
        })
        .collect();
    Ok(SearchObservation {
        response: outcome.response,
        pre_rerank,
        literal_verified: outcome.literal_verified,
    })
}

struct RunOutcome {
    response: SearchResponse,
    literal_verified: usize,
    #[cfg(feature = "search-eval")]
    pre_rerank: Vec<index::HitDoc>,
}

impl RunOutcome {
    fn plain(response: SearchResponse, literal_verified: usize) -> RunOutcome {
        RunOutcome {
            response,
            literal_verified,
            #[cfg(feature = "search-eval")]
            pre_rerank: Vec::new(),
        }
    }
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

fn literal_missing_hint(single_word: bool, configured: bool) -> &'static str {
    match (single_word, configured) {
        (true, true) => {
            "literal mode needs trigrams (tri), but the active index was built without them; \
             use mode=token for a complete word or single-repo grep -F"
        }
        (false, true) => {
            "literal mode needs trigrams (tri), but the active index was built without them; \
             use single-repo grep -F"
        }
        (true, false) => {
            "literal mode needs a word bounded inside the query; use mode=token for a complete \
             word, enable trigrams (tri), or use single-repo grep -F"
        }
        (false, false) => {
            "literal mode needs a full word bounded inside the query; enable trigrams (tri) or \
             use single-repo grep -F"
        }
    }
}

fn literal_too_short_hint(single_word: bool) -> &'static str {
    if single_word {
        "literal mode needs a word bounded inside the query, and trigrams need at least 3 \
         characters; use mode=token for a complete word or use single-repo grep -F"
    } else {
        "literal mode needs a full word bounded inside the query, and trigrams need at least 3 \
         characters; use single-repo grep -F"
    }
}

fn literal_query(query: &str) -> Result<LiteralQuery, gitfar_proto::ErrorBody> {
    let terms = text::literal_terms(query);
    let trigrams_required = terms.required.is_empty();
    if trigrams_required && query.chars().count() < 3 {
        return Err(invalid(literal_too_short_hint(terms.single_word)));
    }
    Ok(LiteralQuery {
        text: query.to_owned(),
        required: terms.required,
        boost: terms.boost,
        trigrams_required,
        single_word: terms.single_word,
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
    #[cfg(feature = "search-eval")] observe: bool,
) -> Result<RunOutcome, gitfar_proto::ErrorBody> {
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
        let has_tri = cache
            .search_index()
            .snapshot()
            .is_some_and(|s| s.has_trigrams());
        check_literal_capability(&prepared, has_tri, cfg.search.trigrams)?;
        return Ok(RunOutcome::plain(
            empty_response(route, SearchCoverage::Ready),
            0,
        ));
    }

    let explicit = req.repos.is_some();
    let mut ready = Vec::new();
    for url in &targets {
        let cred = authorize(&cfg, scope, url).ok().flatten();
        match cache.readiness(url, cred) {
            Readiness::Ready => ready.push(url.clone()),
            Readiness::Invalid if explicit => {
                return Err(gitfar_proto::ErrorBody::new(
                    gitfar_proto::ErrorCode::UpstreamUnavailable,
                    format!("upstream rejected the credential for {url}"),
                ));
            }
            _ => {}
        }
    }
    if ready.is_empty() {
        let has_tri = cache
            .search_index()
            .snapshot()
            .is_some_and(|s| s.has_trigrams());
        check_literal_capability(&prepared, has_tri, cfg.search.trigrams)?;
        return Ok(RunOutcome::plain(
            empty_response(route, SearchCoverage::NotReady),
            0,
        ));
    }

    let search = cache.search_index().clone();
    let configured_trigrams = cfg.search.trigrams;
    let snap = match search.snapshot() {
        Some(snap) => snap,
        None => {
            check_literal_capability(&prepared, false, configured_trigrams)?;
            return Ok(RunOutcome::plain(
                empty_response(route, SearchCoverage::NotReady),
                0,
            ));
        }
    };
    check_literal_capability(&prepared, snap.has_trigrams(), configured_trigrams)?;
    let serving_rules = text::rules(snap.has_trigrams());
    let states = {
        let snap2 = snap.clone();
        tokio::task::spawn_blocking(move || snap2.repo_states())
            .await
            .map_err(internal)?
            .map_err(internal)?
    };
    // Only ready targets with a current-rule marker in the pinned snapshot need a local Git read;
    // authorization and request filtering have already narrowed `targets`.
    let mut items = Vec::new();
    for url in ready {
        let Some(st) = states.get(&url) else {
            continue;
        };
        if st.rules != serving_rules {
            continue;
        }
        let guard = cache.lock(&url).read_owned().await;
        let path = cache.path(&url);
        if path.exists() {
            items.push(RepoItem {
                url,
                path,
                _guard: guard,
            });
        }
    }
    if items.is_empty() {
        return Ok(RunOutcome::plain(
            empty_response(route, SearchCoverage::NotReady),
            0,
        ));
    }
    let outcome = tokio::task::spawn_blocking(move || {
        search_snapshot(
            &snap,
            &states,
            &targets,
            &items,
            &prepared,
            configured_trigrams,
            #[cfg(feature = "search-eval")]
            observe,
        )
    })
    .await
    .map_err(internal)??;
    Ok(outcome)
}

fn check_literal_capability(
    prepared: &Prepared,
    has_trigrams: bool,
    configured_trigrams: bool,
) -> Result<(), gitfar_proto::ErrorBody> {
    if let Some(q) = &prepared.literal_matcher {
        if q.trigrams_required && !has_trigrams {
            return Err(invalid(literal_missing_hint(
                q.single_word,
                configured_trigrams,
            )));
        }
    }
    Ok(())
}

fn search_snapshot(
    snap: &Snapshot,
    states: &BTreeMap<String, index::RepoState>,
    targets: &[String],
    items: &[RepoItem],
    prepared: &Prepared,
    configured_trigrams: bool,
    #[cfg(feature = "search-eval")] observe: bool,
) -> Result<RunOutcome, gitfar_proto::ErrorBody> {
    check_literal_capability(prepared, snap.has_trigrams(), configured_trigrams)?;
    let serving_rules = text::rules(snap.has_trigrams());
    let mut usable: BTreeMap<String, String> = BTreeMap::new();
    let mut lagging = false;
    let mut definition_incomplete = false;
    for item in items {
        let Some(st) = states.get(&item.url) else {
            continue;
        };
        match inspect_repo_index_state(&item.path, Some(st), serving_rules) {
            RepoIndexState::Current => {}
            RepoIndexState::Lagging => lagging = true,
            RepoIndexState::Unavailable => continue,
        }
        if st.syntax_fallback_files() > 0 {
            definition_incomplete = true;
        }
        usable.insert(item.url.clone(), st.commit.clone());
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
    #[cfg(feature = "search-eval")]
    let mut pre_rerank = Vec::new();
    let mut glossary_only = false;
    let mut literal_truncated = false;
    let mut literal_verified = 0;
    let mut route = prepared.initial_route();
    if !usable.is_empty() {
        let run_query = |matcher: QueryMatcher| {
            let q = QueryInput {
                repos: usable.keys().cloned().collect(),
                matcher,
                lang: prepared.lang.clone(),
                path_prefix: prepared.path_prefix.clone(),
                prefer_tests: prepared.prefer_tests,
            };
            #[cfg(feature = "search-eval")]
            {
                if observe {
                    return snap.search_observed(&q);
                }
            }
            snap.search(&q)
        };
        match prepared.requested {
            SearchMode::Auto => {
                if prepared.auto_primary == SearchMode::Words {
                    let r = run_query(prepared.words_matcher.clone()).map_err(internal)?;
                    route = SearchMode::Words;
                    glossary_only = r.glossary_only;
                    #[cfg(feature = "search-eval")]
                    {
                        pre_rerank = r.pre_rerank;
                    }
                    docs = r.docs;
                } else {
                    let primary_matcher = if prepared.auto_primary == SearchMode::Definition {
                        prepared.definition_matcher.clone()
                    } else {
                        prepared.token_matcher.clone()
                    };
                    let first = run_query(primary_matcher).map_err(internal)?;
                    if first.docs.is_empty() {
                        let second = run_query(prepared.words_matcher.clone()).map_err(internal)?;
                        warnings.push(SearchWarning::AutoFallback);
                        route = SearchMode::Words;
                        glossary_only = second.glossary_only;
                        #[cfg(feature = "search-eval")]
                        {
                            pre_rerank = second.pre_rerank;
                        }
                        docs = second.docs;
                    } else {
                        route = prepared.auto_primary;
                        #[cfg(feature = "search-eval")]
                        {
                            pre_rerank = first.pre_rerank;
                        }
                        docs = first.docs;
                    }
                }
            }
            SearchMode::Token => {
                let r = run_query(prepared.token_matcher.clone()).map_err(internal)?;
                route = SearchMode::Token;
                #[cfg(feature = "search-eval")]
                {
                    pre_rerank = r.pre_rerank;
                }
                docs = r.docs;
            }
            SearchMode::Definition => {
                let r = run_query(prepared.definition_matcher.clone()).map_err(internal)?;
                route = SearchMode::Definition;
                #[cfg(feature = "search-eval")]
                {
                    pre_rerank = r.pre_rerank;
                }
                docs = r.docs;
            }
            SearchMode::Words => {
                let r = run_query(prepared.words_matcher.clone()).map_err(internal)?;
                route = SearchMode::Words;
                glossary_only = r.glossary_only;
                #[cfg(feature = "search-eval")]
                {
                    pre_rerank = r.pre_rerank;
                }
                docs = r.docs;
            }
            SearchMode::Literal => {
                let q = prepared
                    .literal_matcher
                    .clone()
                    .ok_or_else(|| internal("literal query missing"))?;
                let r = run_query(QueryMatcher::Literal(q)).map_err(internal)?;
                route = SearchMode::Literal;
                #[cfg(feature = "search-eval")]
                {
                    pre_rerank = r.pre_rerank;
                }
                docs = r.docs;
                literal_truncated = r.literal_truncated;
                literal_verified = r.literal_verified;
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
    Ok(RunOutcome {
        response: SearchResponse {
            hits,
            diagnostics: SearchDiagnostics {
                route,
                warnings,
                coverage,
            },
        },
        literal_verified,
        #[cfg(feature = "search-eval")]
        pre_rerank,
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
