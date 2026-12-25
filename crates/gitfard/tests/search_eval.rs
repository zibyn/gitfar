//! Ticket 12 evaluation harness: real HTTP/CLI/MCP two-repository verification followed by a
//! synthetic 1,000-repository benchmark. Both tests are ignored so normal suites stay fast:
//!
//!   cargo build --release --locked -p gitfar -p gitfard
//!   cargo test --release --locked -p gitfard --features search-eval --test search_eval -- --ignored --nocapture --test-threads=1
//!
//! Raw, desensitized measurements are written to a temporary output directory; the committed
//! report is `research/tantivy-search-evaluation.md`.

#![allow(clippy::too_many_arguments)]

mod support;

#[path = "support/eval.rs"]
mod eval;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gitfar_proto::SearchRequest;
use gitfard::config::ConfigHandle;
use gitfard::http::TokenCtx;
use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, TokenSpec, GOOD_TOKEN, SCOPED_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";
const BETA: &str = "example.com/acme/beta";
const NOISE: &str = "example.com/acme/noise";
const SCOPED_ID: &str = "scoped";
const SYNTH_HOST: &str = "example.com/synth";
const HIDDEN: &str = "example.com/other/hidden-distractor";
const SYNTH_SEED: u64 = 0x5EED_1234_5678_9ABC;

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

// ---------------------------------------------------------------------------
// Common query, outcome and metric model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize)]
struct Target {
    repo: String,
    commit: String,
    path: String,
    symbol: Option<String>,
    start_line: Option<u32>,
    end_line: Option<u32>,
}

#[derive(Clone, Debug)]
struct QuerySpec {
    id: &'static str,
    category: &'static str,
    mode: Option<&'static str>,
    query: String,
    repos: Vec<String>,
    lang: Option<String>,
    path_prefix: Option<String>,
    prefer: Option<&'static str>,
    k: u32,
    targets: Vec<Target>,
    /// Restrict the untruncated raw scan to these repos (used for the controlled split probe).
    scan_repos: Option<Vec<String>>,
    /// Scan raw Git content even when the query has no gold target (miss classification probe).
    scan_only: bool,
}

impl QuerySpec {
    fn request_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("query".into(), json!(self.query));
        if let Some(mode) = self.mode {
            m.insert("mode".into(), json!(mode));
        }
        if !self.repos.is_empty() {
            m.insert("repos".into(), json!(self.repos));
        }
        if let Some(lang) = &self.lang {
            m.insert("lang".into(), json!(lang));
        }
        if let Some(prefix) = &self.path_prefix {
            m.insert("path_prefix".into(), json!(prefix));
        }
        if let Some(prefer) = self.prefer {
            m.insert("prefer".into(), json!(prefer));
        }
        m.insert("k".into(), json!(self.k));
        Value::Object(m)
    }

    fn request(&self) -> SearchRequest {
        serde_json::from_value(self.request_value()).unwrap()
    }

    fn requested_mode(&self) -> &'static str {
        self.mode.unwrap_or("auto")
    }
}

#[derive(Clone, Debug)]
struct HitView {
    repo: String,
    resolved_commit: String,
    path: String,
    start_line: u32,
    end_line: u32,
    lang: String,
    symbol: Option<String>,
    snippet: String,
}

#[derive(Clone, Debug)]
struct CandidateView {
    repo: String,
    path: String,
    start_line: u32,
    end_line: u32,
    symbol: Option<String>,
    #[allow(dead_code)]
    is_test: bool,
}

#[derive(Clone, Debug)]
struct Outcome {
    spec: usize,
    status: u16,
    error_code: Option<String>,
    error_message: Option<String>,
    route: Option<String>,
    coverage: Option<String>,
    warnings: Vec<String>,
    hits: Vec<HitView>,
    pre_rerank: Vec<CandidateView>,
    literal_verified: usize,
    latency_ms: f64,
    raw_response: Value,
}

fn parse_hits(resp: &Value) -> Vec<HitView> {
    resp["hits"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|h| HitView {
                    repo: h["repo"].as_str().unwrap_or_default().to_owned(),
                    resolved_commit: h["resolved_commit"].as_str().unwrap_or_default().to_owned(),
                    path: h["path"].as_str().unwrap_or_default().to_owned(),
                    start_line: h["start_line"].as_u64().unwrap_or(0) as u32,
                    end_line: h["end_line"].as_u64().unwrap_or(0) as u32,
                    lang: h["lang"].as_str().unwrap_or_default().to_owned(),
                    symbol: h["symbol"].as_str().map(str::to_owned),
                    snippet: h["snippet"].as_str().unwrap_or_default().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_warnings(resp: &Value) -> Vec<String> {
    resp["diagnostics"]["warnings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_unsupported(o: &Outcome) -> bool {
    o.status == 400
        && o.error_code.as_deref() == Some("invalid_argument")
        && o.error_message
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("trigram")
}

fn target_matches_hit(t: &Target, h: &HitView) -> bool {
    if h.repo != t.repo || h.resolved_commit != t.commit || h.path != t.path {
        return false;
    }
    if let Some(symbol) = &t.symbol {
        if h.symbol.as_deref() != Some(symbol.as_str()) {
            return false;
        }
    }
    match (t.start_line, t.end_line) {
        (Some(start), Some(end)) => h.start_line <= start && h.end_line >= end,
        (Some(line), None) => h.start_line <= line && line <= h.end_line,
        (None, Some(line)) => h.start_line <= line && line <= h.end_line,
        (None, None) => true,
    }
}

fn target_matches_candidate(t: &Target, c: &CandidateView) -> bool {
    if c.repo != t.repo || c.path != t.path {
        return false;
    }
    if let Some(symbol) = &t.symbol {
        if c.symbol.as_deref() != Some(symbol.as_str()) {
            return false;
        }
    }
    match (t.start_line, t.end_line) {
        (Some(start), Some(end)) => c.start_line <= start && c.end_line >= end,
        (Some(line), None) => c.start_line <= line && line <= c.end_line,
        (None, Some(line)) => c.start_line <= line && line <= c.end_line,
        (None, None) => true,
    }
}

#[derive(Clone, Default, Debug, serde::Serialize)]
struct MetricSummary {
    requests: usize,
    target_requests: usize,
    targets_total: usize,
    targets_top8: usize,
    targets_pool80: usize,
    hit_at_8: usize,
    mrr_at_8_sum: f64,
    coverage_at_8_sum: f64,
    recall_at_80_sum: f64,
    zero_results: usize,
    unsupported: usize,
    errors: usize,
    literal_requests: usize,
    literal_truncations: usize,
    context_truncations: usize,
    review_count: usize,
    total_hits: usize,
    latencies_ms: Vec<f64>,
}

impl MetricSummary {
    fn hit_at_8(&self) -> f64 {
        if self.target_requests == 0 {
            0.0
        } else {
            self.hit_at_8 as f64 / self.target_requests as f64
        }
    }

    fn mrr_at_8(&self) -> f64 {
        if self.target_requests == 0 {
            0.0
        } else {
            self.mrr_at_8_sum / self.target_requests as f64
        }
    }

    fn coverage_at_8(&self) -> f64 {
        if self.target_requests == 0 {
            0.0
        } else {
            self.coverage_at_8_sum / self.target_requests as f64
        }
    }

    fn recall_at_80(&self) -> f64 {
        if self.target_requests == 0 {
            0.0
        } else {
            self.recall_at_80_sum / self.target_requests as f64
        }
    }

    fn literal_truncation_rate(&self) -> f64 {
        if self.literal_requests == 0 {
            0.0
        } else {
            self.literal_truncations as f64 / self.literal_requests as f64
        }
    }

    fn p95_ms(&self) -> f64 {
        percentile(&self.latencies_ms, 0.95)
    }
}

fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn summarize(outcomes: &[Outcome], queries: &[QuerySpec]) -> MetricSummary {
    let mut m = MetricSummary::default();
    for o in outcomes {
        let q = &queries[o.spec];
        m.requests += 1;
        m.total_hits += o.hits.len();
        m.latencies_ms.push(o.latency_ms);
        m.review_count += o.literal_verified;
        if o.status == 200 {
            if o.hits.is_empty() {
                m.zero_results += 1;
            }
            if q.requested_mode() == "literal" {
                m.literal_requests += 1;
                if o.warnings
                    .iter()
                    .any(|w| w == "literal_verification_pool_truncated")
                {
                    m.literal_truncations += 1;
                }
            }
            if o.warnings.iter().any(|w| w == "context_budget_truncated") {
                m.context_truncations += 1;
            }
        } else if is_unsupported(o) {
            m.unsupported += 1;
        } else {
            m.errors += 1;
        }
        if !q.targets.is_empty() {
            m.target_requests += 1;
            m.targets_total += q.targets.len();
            let top8 = &o.hits[..o.hits.len().min(8)];
            let matched: usize = q
                .targets
                .iter()
                .filter(|t| top8.iter().any(|h| target_matches_hit(t, h)))
                .count();
            let pool_matched: usize = q
                .targets
                .iter()
                .filter(|t| o.pre_rerank.iter().any(|c| target_matches_candidate(t, c)))
                .count();
            m.targets_top8 += matched;
            m.targets_pool80 += pool_matched;
            m.coverage_at_8_sum += matched as f64 / q.targets.len() as f64;
            m.recall_at_80_sum += pool_matched as f64 / q.targets.len() as f64;
            let first_rank = top8
                .iter()
                .enumerate()
                .find(|(_, h)| q.targets.iter().any(|t| target_matches_hit(t, h)))
                .map(|(i, _)| i + 1);
            if let Some(rank) = first_rank {
                m.hit_at_8 += 1;
                m.mrr_at_8_sum += 1.0 / rank as f64;
            }
        }
    }
    m
}

fn metric_json(label: &str, m: &MetricSummary, extra: Value) -> Value {
    let mut v = json!({
        "label": label,
        "requests": m.requests,
        "target_requests": m.target_requests,
        "targets_total": m.targets_total,
        "targets_top8": m.targets_top8,
        "targets_pool80": m.targets_pool80,
        "hit_at_8": m.hit_at_8(),
        "mrr_at_8": m.mrr_at_8(),
        "coverage_at_8": m.coverage_at_8(),
        "recall_at_80": m.recall_at_80(),
        "zero_results": m.zero_results,
        "unsupported": m.unsupported,
        "errors": m.errors,
        "literal_requests": m.literal_requests,
        "literal_truncations": m.literal_truncations,
        "literal_truncation_rate": m.literal_truncation_rate(),
        "context_truncations": m.context_truncations,
        "review_count": m.review_count,
        "total_hits": m.total_hits,
        "p95_ms": m.p95_ms(),
    });
    if let (Some(obj), Some(extra_obj)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra_obj {
            obj.insert(k.clone(), val.clone());
        }
    }
    v
}

fn print_metrics(label: &str, m: &MetricSummary) {
    println!(
        "metric label={label} requests={} target_requests={} targets_total={} targets_top8={} \
         targets_pool80={} hit_at_8={:.4} mrr_at_8={:.4} coverage_at_8={:.4} recall_at_80={:.4} \
         zero_results={} unsupported={} errors={} literal_requests={} literal_truncations={} \
         literal_truncation_rate={:.4} context_truncations={} review_count={} total_hits={} p95_ms={:.3}",
        m.requests,
        m.target_requests,
        m.targets_total,
        m.targets_top8,
        m.targets_pool80,
        m.hit_at_8(),
        m.mrr_at_8(),
        m.coverage_at_8(),
        m.recall_at_80(),
        m.zero_results,
        m.unsupported,
        m.errors,
        m.literal_requests,
        m.literal_truncations,
        m.literal_truncation_rate(),
        m.context_truncations,
        m.review_count,
        m.total_hits,
        m.p95_ms(),
    );
}

fn group_outcomes<'a>(
    outcomes: &'a [Outcome],
    queries: &[QuerySpec],
    key: impl Fn(&Outcome, &QuerySpec) -> String,
) -> BTreeMap<String, Vec<&'a Outcome>> {
    let mut map: BTreeMap<String, Vec<&Outcome>> = BTreeMap::new();
    for o in outcomes {
        map.entry(key(o, &queries[o.spec])).or_default().push(o);
    }
    map
}

fn print_breakdowns(label: &str, outcomes: &[Outcome], queries: &[QuerySpec]) -> Value {
    let mut breakdowns = Vec::new();
    // Actual route breakdown (errors grouped under "error").
    let by_route = group_outcomes(outcomes, queries, |o, _| {
        o.route.clone().unwrap_or_else(|| "error".to_owned())
    });
    for (route, group) in &by_route {
        let owned: Vec<Outcome> = group.iter().map(|o| (*o).clone()).collect();
        let m = summarize(&owned, queries);
        print_metrics(&format!("build={label} route={route}"), &m);
        breakdowns.push(metric_json(
            &format!("route={route}"),
            &m,
            json!({"group": "route", "route": route}),
        ));
    }
    let by_requested = group_outcomes(outcomes, queries, |_, q| q.requested_mode().to_owned());
    for (mode, group) in &by_requested {
        let owned: Vec<Outcome> = group.iter().map(|o| (*o).clone()).collect();
        let m = summarize(&owned, queries);
        println!(
            "requested label={label} mode={mode} requests={} hit_at_8={:.4} mrr_at_8={:.4} \
             coverage_at_8={:.4} recall_at_80={:.4} zero_results={} unsupported={} errors={} \
             literal_requests={} literal_truncations={} review_count={}",
            m.requests,
            m.hit_at_8(),
            m.mrr_at_8(),
            m.coverage_at_8(),
            m.recall_at_80(),
            m.zero_results,
            m.unsupported,
            m.errors,
            m.literal_requests,
            m.literal_truncations,
            m.review_count,
        );
        breakdowns.push(metric_json(
            &format!("requested={mode}"),
            &m,
            json!({"group": "requested", "mode": mode}),
        ));
    }
    let by_category = group_outcomes(outcomes, queries, |_, q| q.category.to_owned());
    for (category, group) in &by_category {
        let owned: Vec<Outcome> = group.iter().map(|o| (*o).clone()).collect();
        let m = summarize(&owned, queries);
        println!(
            "category label={label} category={category} requests={} target_requests={} \
             hit_at_8={:.4} mrr_at_8={:.4} coverage_at_8={:.4} recall_at_80={:.4} \
             zero_results={} unsupported={} errors={} literal_truncations={} review_count={}",
            m.requests,
            m.target_requests,
            m.hit_at_8(),
            m.mrr_at_8(),
            m.coverage_at_8(),
            m.recall_at_80(),
            m.zero_results,
            m.unsupported,
            m.errors,
            m.literal_truncations,
            m.review_count,
        );
        breakdowns.push(metric_json(
            &format!("category={category}"),
            &m,
            json!({"group": "category", "category": category}),
        ));
    }
    Value::Array(breakdowns)
}

// ---------------------------------------------------------------------------
// Request execution and interleaved warmup/measurement
// ---------------------------------------------------------------------------

async fn warmup_request(server: std::net::SocketAddr, token: &str, q: &QuerySpec) {
    let body = q.request_value();
    let (status, r) =
        eval::http_json(server, "POST", "/v2/search_code", Some(token), Some(&body)).await;
    assert!(
        status == 200 || status == 400,
        "warmup {}: {status} {r}",
        q.id
    );
}

async fn measure_one(
    server: std::net::SocketAddr,
    token: &str,
    token_ctx: &TokenCtx,
    config: &Arc<ConfigHandle>,
    cache: &Arc<gitfard::cache::RepoCache>,
    q: &QuerySpec,
    spec_idx: usize,
) -> Outcome {
    let body = q.request_value();
    let started = Instant::now();
    let (status, raw_response) =
        eval::http_json(server, "POST", "/v2/search_code", Some(token), Some(&body)).await;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    let obs = gitfard::search::observe(config, cache, token_ctx, q.request()).await;
    let (pre_rerank, literal_verified) = match (&obs, status) {
        (Ok(o), 200) => {
            let observed = serde_json::to_value(&o.response).unwrap();
            assert_eq!(
                observed, raw_response,
                "offline observation diverged from HTTP response for {}",
                q.id
            );
            (
                o.pre_rerank
                    .iter()
                    .map(|c| CandidateView {
                        repo: c.repo.clone(),
                        path: c.path.clone(),
                        start_line: c.start_line,
                        end_line: c.end_line,
                        symbol: c.symbol.clone(),
                        is_test: c.is_test,
                    })
                    .collect(),
                o.literal_verified,
            )
        }
        (Err(e), s) if s != 200 => {
            let observed = serde_json::to_value(e).unwrap();
            assert_eq!(
                observed["error"]["code"], raw_response["error"]["code"],
                "offline observation error diverged for {}",
                q.id
            );
            assert_eq!(
                observed["error"]["message"], raw_response["error"]["message"],
                "offline observation error message diverged for {}",
                q.id
            );
            (Vec::new(), 0)
        }
        (Ok(_), s) => panic!("HTTP error/observation mismatch for {}: status {s}", q.id),
        (Err(e), 200) => panic!("HTTP ok but observation failed for {}: {e:?}", q.id),
        (Err(e), s) => panic!(
            "unexpected status {s} with observation error for {}: {e:?}",
            q.id
        ),
    };
    Outcome {
        spec: spec_idx,
        status,
        error_code: raw_response["error"]["code"].as_str().map(str::to_owned),
        error_message: raw_response["error"]["message"].as_str().map(str::to_owned),
        route: raw_response["diagnostics"]["route"]
            .as_str()
            .map(str::to_owned),
        coverage: raw_response["diagnostics"]["coverage"]
            .as_str()
            .map(str::to_owned),
        warnings: parse_warnings(&raw_response),
        hits: parse_hits(&raw_response),
        pre_rerank,
        literal_verified,
        latency_ms,
        raw_response,
    }
}

/// Interleaves warmup and measurement passes in alternating query orders, then records three
/// measurement passes. Same commits, limits and query set across builds.
async fn measure_quality(
    server: std::net::SocketAddr,
    token: &str,
    token_ctx: &TokenCtx,
    config: &Arc<ConfigHandle>,
    cache: &Arc<gitfard::cache::RepoCache>,
    queries: &[QuerySpec],
) -> Vec<Outcome> {
    for q in queries {
        warmup_request(server, token, q).await;
    }
    let mut outcomes = Vec::new();
    for (idx, q) in queries.iter().enumerate().rev() {
        outcomes.push(measure_one(server, token, token_ctx, config, cache, q, idx).await);
    }
    for q in queries.iter().rev() {
        warmup_request(server, token, q).await;
    }
    for (idx, q) in queries.iter().enumerate() {
        outcomes.push(measure_one(server, token, token_ctx, config, cache, q, idx).await);
    }
    for q in queries.iter().rev() {
        warmup_request(server, token, q).await;
    }
    for (idx, q) in queries.iter().enumerate().rev() {
        outcomes.push(measure_one(server, token, token_ctx, config, cache, q, idx).await);
    }
    outcomes
}

// ---------------------------------------------------------------------------
// Direct Git verification, read-back and raw-scan miss attribution
// ---------------------------------------------------------------------------

#[derive(Default, Clone, Debug, serde::Serialize)]
struct VerificationStats {
    hits_checked_against_git: usize,
    literal_hits_checked: usize,
    literal_unique_readbacks: usize,
    literal_candidates_checked: usize,
    verbatim_false_positives: usize,
    wrong_sha: usize,
    coordinate_mismatches: usize,
    authz_violations: usize,
    protocol_violations: usize,
    raw_matches_total: usize,
    raw_eligible_matches: usize,
    raw_filtered_matches: usize,
    filtered_misses: BTreeMap<String, u64>,
    split_misses: u64,
    candidate_pool_misses: u64,
    unsupported_raw_misses: u64,
    output_misses: u64,
}

#[derive(Default)]
struct RawScanCache {
    scans: HashMap<(String, String, String), Vec<eval::RawMatch>>,
    blobs: HashMap<(String, String, String), Vec<u8>>,
    lines: HashMap<(String, String, String), Vec<String>>,
    readbacks: HashMap<(String, String, String, u32, u32), bool>,
}

fn readback_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n')
        .map(|line| {
            line.split_once('\t')
                .map(|(_, rest)| rest.to_owned())
                .unwrap_or_else(|| line.to_owned())
        })
        .collect()
}

fn git_file_bytes(
    cache: &mut RawScanCache,
    cached_dir: &Path,
    repo: &str,
    sha: &str,
    path: &str,
) -> Vec<u8> {
    let key = (repo.to_owned(), sha.to_owned(), path.to_owned());
    if let Some(bytes) = cache.blobs.get(&key) {
        return bytes.clone();
    }
    let bare = eval::cached_bare(cached_dir, repo);
    let bytes = eval::git_show(&bare, sha, path);
    cache.blobs.insert(key, bytes.clone());
    bytes
}

fn git_file_lines(
    cache: &mut RawScanCache,
    cached_dir: &Path,
    repo: &str,
    sha: &str,
    path: &str,
) -> Vec<String> {
    let key = (repo.to_owned(), sha.to_owned(), path.to_owned());
    if let Some(lines) = cache.lines.get(&key) {
        return lines.clone();
    }
    let bytes = git_file_bytes(cache, cached_dir, repo, sha, path);
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    cache.lines.insert(key, lines.clone());
    lines
}

fn raw_scan_repo(
    cache: &mut RawScanCache,
    cached_dir: &Path,
    repo: &str,
    sha: &str,
    query: &str,
) -> Vec<eval::RawMatch> {
    let key = (repo.to_owned(), sha.to_owned(), query.to_owned());
    if let Some(matches) = cache.scans.get(&key) {
        return matches.clone();
    }
    let bare = eval::cached_bare(cached_dir, repo);
    let matches = eval::raw_exact_scan(&bare, sha, query);
    cache.scans.insert(key, matches.clone());
    matches
}

fn covers_line(candidates: &[CandidateView], repo: &str, path: &str, start: u32, end: u32) -> bool {
    candidates
        .iter()
        .any(|c| c.repo == repo && c.path == path && c.start_line <= start && c.end_line >= end)
}

fn hits_cover_line(hits: &[HitView], repo: &str, path: &str, start: u32, end: u32) -> bool {
    hits.iter()
        .any(|h| h.repo == repo && h.path == path && h.start_line <= start && h.end_line >= end)
}

async fn verify_outcomes(
    outcomes: &[Outcome],
    queries: &[QuerySpec],
    server: std::net::SocketAddr,
    token: &str,
    cached_dir: &Path,
    expected_shas: &BTreeMap<String, String>,
    allowed_repos: &BTreeSet<String>,
    verify_all_readbacks: bool,
    raw_cache: &mut RawScanCache,
) -> VerificationStats {
    let mut stats = VerificationStats::default();
    let mut raw_scanned_specs = BTreeSet::new();
    for o in outcomes {
        let q = &queries[o.spec];
        let literal = q.requested_mode() == "literal";
        for c in &o.pre_rerank {
            if !allowed_repos.contains(&c.repo) {
                stats.authz_violations += 1;
            }
        }
        if literal {
            for c in &o.pre_rerank {
                let Some(sha) = expected_shas.get(&c.repo) else {
                    continue;
                };
                stats.literal_candidates_checked += 1;
                let lines = git_file_lines(raw_cache, cached_dir, &c.repo, sha, &c.path);
                let start = c.start_line as usize;
                let end = c.end_line as usize;
                if start == 0 || end < start || end > lines.len() {
                    stats.coordinate_mismatches += 1;
                    continue;
                }
                let text: String = lines[start - 1..end].concat();
                if !text.contains(&q.query) {
                    stats.verbatim_false_positives += 1;
                }
            }
        }
        for h in &o.hits {
            stats.hits_checked_against_git += 1;
            if !allowed_repos.contains(&h.repo) {
                stats.authz_violations += 1;
            }
            let valid_sha = h.resolved_commit.len() == 40
                && h.resolved_commit.chars().all(|c| c.is_ascii_hexdigit());
            if !valid_sha
                || h.start_line == 0
                || h.end_line < h.start_line
                || h.path.is_empty()
                || h.lang.is_empty()
            {
                stats.protocol_violations += 1;
            }
            if let Some(expected) = expected_shas.get(&h.repo) {
                if &h.resolved_commit != expected {
                    stats.wrong_sha += 1;
                }
            }
            if literal && !h.snippet.contains(&q.query) {
                stats.verbatim_false_positives += 1;
            }
            if let Some(coverage) = &o.coverage {
                if !matches!(coverage.as_str(), "ready" | "partial" | "not_ready") {
                    stats.protocol_violations += 1;
                }
            } else if o.status == 200 {
                stats.protocol_violations += 1;
            }
            let lines = git_file_lines(raw_cache, cached_dir, &h.repo, &h.resolved_commit, &h.path);
            let start = h.start_line as usize;
            let end = h.end_line as usize;
            if start == 0 || end < start || end > lines.len() {
                stats.coordinate_mismatches += 1;
            } else {
                let expected: String = lines[start - 1..end].concat();
                if expected != h.snippet {
                    stats.coordinate_mismatches += 1;
                }
            }
            if literal {
                stats.literal_hits_checked += 1;
            }
            if literal || verify_all_readbacks {
                let rb_key = (
                    h.repo.clone(),
                    h.resolved_commit.clone(),
                    h.path.clone(),
                    h.start_line,
                    h.end_line,
                );
                let already = raw_cache.readbacks.get(&rb_key).copied().unwrap_or(false);
                if !already {
                    raw_cache.readbacks.insert(rb_key, true);
                    if literal {
                        stats.literal_unique_readbacks += 1;
                    }
                    let body = json!({
                        "repo": h.repo,
                        "rev": h.resolved_commit,
                        "path": h.path,
                        "start_line": h.start_line,
                        "end_line": h.end_line,
                    });
                    let (status, read) =
                        eval::http_json(server, "POST", "/v1/read", Some(token), Some(&body)).await;
                    if status != 200 || read["resolved_commit"] != json!(h.resolved_commit) {
                        stats.coordinate_mismatches += 1;
                    } else {
                        let got = readback_lines(read["text"].as_str().unwrap_or_default());
                        let git = git_file_lines(
                            raw_cache,
                            cached_dir,
                            &h.repo,
                            &h.resolved_commit,
                            &h.path,
                        );
                        let start = h.start_line as usize;
                        let end = h.end_line as usize;
                        if start > end || end > git.len() || got != git[start - 1..end] {
                            stats.coordinate_mismatches += 1;
                        }
                    }
                }
            }
        }
        if literal && (q.scan_only || !q.targets.is_empty()) && raw_scanned_specs.insert(o.spec) {
            let repos: Vec<String> = match &q.scan_repos {
                Some(list) => list.clone(),
                None => allowed_repos.iter().cloned().collect(),
            };
            let unsupported = is_unsupported(o);
            for repo in repos {
                let Some(sha) = expected_shas.get(&repo) else {
                    continue;
                };
                let raw = raw_scan_repo(raw_cache, cached_dir, &repo, sha, &q.query);
                for m in raw {
                    stats.raw_matches_total += 1;
                    let bytes = git_file_bytes(raw_cache, cached_dir, &repo, sha, &m.path);
                    if let Some(reason) = eval::skip_reason(&bytes) {
                        stats.raw_filtered_matches += 1;
                        *stats.filtered_misses.entry(reason.to_owned()).or_default() += 1;
                        continue;
                    }
                    stats.raw_eligible_matches += 1;
                    let newlines = q.query.matches('\n').count() as u32;
                    let end_line = m.line + newlines;
                    let covered = covers_line(&o.pre_rerank, &repo, &m.path, m.line, end_line);
                    if covered {
                        if !hits_cover_line(&o.hits, &repo, &m.path, m.line, end_line) {
                            stats.output_misses += 1;
                        }
                    } else if unsupported {
                        stats.unsupported_raw_misses += 1;
                    } else if q.query.contains('\n') && (m.line - 1) / 80 != (end_line - 1) / 80 {
                        stats.split_misses += 1;
                    } else {
                        stats.candidate_pool_misses += 1;
                    }
                }
            }
        }
    }
    stats
}

// ---------------------------------------------------------------------------
// Small two-repository scenario
// ---------------------------------------------------------------------------

struct SmallCorpus {
    shas: BTreeMap<String, String>,
    alpha_billing: String,
    alpha_logs: String,
    beta_refund: String,
    alpha_reconcile: String,
    alpha_reconcile_test: String,
    alpha_error: String,
    beta_error: String,
}

type FileList = Vec<(String, Vec<u8>)>;

fn small_files() -> (FileList, FileList, FileList) {
    let billing = "pub struct Billing;\n\
\n\
impl Billing {\n\
    /// Retry the refund when payment fails.\n\
    pub fn refund_failure_retry(&self, amount: u32) -> bool {\n\
        if amount == 0 {\n\
            return false;\n\
        }\n\
        let refund = amount;\n\
        let retry = true;\n\
        retry && refund > 0\n\
    }\n\
\n\
    pub fn settle_refund(&self, amount: u32) -> bool {\n\
        let refund = amount;\n\
        refund > 0\n\
    }\n\
}\n";
    let caller = "fn call() {\n    client.refund(amount);\n}\n";
    let error = "pub const REFUND_ERROR_CODE: &str = \"E_0042_00_07\";\n";
    let logs = "2026-01-02T03:04:05Z INFO worker started\n\
2026-01-02T03:04:06Z ERROR refund job job_7f3a9c failed code E_0042_00_07 retrying\n\
2026-01-02T03:04:07Z WARN retry scheduled for job_7f3a9c after E_0042_00_07\n\
2026-01-02T03:04:08Z ERROR retry exhausted for E_0042_00_07\n";
    let reconcile = "pub fn reconcile_refund_batch() -> u32 {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    refund + retry\n\
}\n";
    let reconcile_test = "#[test]\n\
fn reconcile_refund_batch_handles_retry() {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    assert_eq!(refund + retry, 3);\n\
}\n";
    let reset = "pub fn reset() {}\n";
    let mut split = String::new();
    for i in 1..=90 {
        if i == 80 {
            split.push_str("SPLIT_ALPHA_BOUNDARY\n");
        } else if i == 81 {
            split.push_str("CONTINUATION_MARKER\n");
        } else if i == 82 {
            split.push_str("END_MARKER\n");
        } else {
            split.push_str(&format!("split filler line {i:03}\n"));
        }
    }
    let mut long_line = "x".repeat(3300);
    long_line.push_str(" ettle_refund(&self, amount: u32) -> bool {\n");
    let mut non_utf8 = vec![0xff, 0xfe];
    non_utf8.extend_from_slice(b" ettle_refund(&self, amount: u32) -> bool {\n");
    let mut too_large = Vec::new();
    for i in 0..64000 {
        too_large.extend_from_slice(format!("large filler line {i:05}\n").as_bytes());
    }
    too_large.extend_from_slice(b"ettle_refund(&self, amount: u32) -> bool {\n");

    let alpha: Vec<(String, Vec<u8>)> = vec![
        ("src/billing.rs".into(), billing.as_bytes().to_vec()),
        ("src/caller.rs".into(), caller.as_bytes().to_vec()),
        ("src/error.rs".into(), error.as_bytes().to_vec()),
        ("src/logs/app.log".into(), logs.as_bytes().to_vec()),
        ("src/reconcile.rs".into(), reconcile.as_bytes().to_vec()),
        (
            "tests/reconcile_test.rs".into(),
            reconcile_test.as_bytes().to_vec(),
        ),
        ("src/reset.rs".into(), reset.as_bytes().to_vec()),
        ("src/split90.txt".into(), split.into_bytes()),
        (
            "assets/trunc_binary.bin".into(),
            b"\0\0ettle_refund(&self, amount: u32) -> bool {\n".to_vec(),
        ),
        ("src/trunc_long_line.txt".into(), long_line.into_bytes()),
        ("src/trunc_non_utf8.txt".into(), non_utf8),
        ("src/trunc_too_large.txt".into(), too_large),
    ];
    let mut beta: Vec<(String, Vec<u8>)> = vec![
        ("src/reset.rs".into(), reset.as_bytes().to_vec()),
        (
            "src/error_beta.rs".into(),
            "pub const BETA_ERROR: &str = \"E_0042_00_07\";\n"
                .as_bytes()
                .to_vec(),
        ),
        (
            "src/refund.rs".into(),
            "pub fn refund_retry() {\n    let refund = 1;\n    let retry = 2;\n    refund + retry\n}\n"
                .as_bytes()
                .to_vec(),
        ),
    ];
    for i in 0..120 {
        beta.push((
            format!("src/pad/pad_{i:03}.rs"),
            format!("pub fn pad_{i:03}(&self, amount: u32) -> bool {{ amount > 0 }}\n")
                .into_bytes(),
        ));
    }
    let noise: Vec<(String, Vec<u8>)> = (0..100)
        .map(|i| {
            (
                format!("src/noise_{i:03}.txt"),
                format!("const NOISE_{i:03}: &str = \"E_0042_00_07\";\n").into_bytes(),
            )
        })
        .collect();
    (alpha, beta, noise)
}

fn base_spec(trigrams: bool, search_repos: Option<&[&str]>, scoped_scope: &[&str]) -> ConfigSpec {
    ConfigSpec::new(&["example.com/acme"], &[ALPHA, BETA, NOISE])
        .search_repos(search_repos)
        .glossary(&[("refund", &["退款"]), ("retry", &["重试"])])
        .tokens(vec![
            TokenSpec::global(),
            TokenSpec::new(SCOPED_ID, SCOPED_TOKEN, Some(scoped_scope)),
        ])
        .search_extra(if trigrams {
            "trigrams = true"
        } else {
            "trigrams = false"
        })
        .extra("clone_concurrency = 8\nwarm_wait = \"30s\"\nbranch_ttl = \"3600s\"")
}

fn build_small_queries(corpus: &SmallCorpus) -> Vec<QuerySpec> {
    let target =
        |repo: &str, commit: &str, path: &str, symbol: Option<&str>, line: Option<u32>| Target {
            repo: repo.to_owned(),
            commit: commit.to_owned(),
            path: path.to_owned(),
            symbol: symbol.map(str::to_owned),
            start_line: line,
            end_line: line,
        };
    let alpha_sha = corpus.shas[ALPHA].clone();
    let beta_sha = corpus.shas[BETA].clone();
    let billing_line = eval::line_of(&corpus.alpha_billing, "pub fn refund_failure_retry");
    let reconcile_line = eval::line_of(&corpus.alpha_reconcile, "pub fn reconcile_refund_batch");
    let reconcile_test_line = eval::line_of(
        &corpus.alpha_reconcile_test,
        "fn reconcile_refund_batch_handles_retry",
    );
    let error_line = eval::line_of(&corpus.alpha_error, "E_0042_00_07");
    let log_line = eval::line_of(&corpus.alpha_logs, "job_7f3a9c");
    let beta_error_line = eval::line_of(&corpus.beta_error, "E_0042_00_07");
    let beta_refund_line = eval::line_of(&corpus.beta_refund, "pub fn refund_retry");
    vec![
        QuerySpec {
            id: "def_refund",
            category: "definition",
            mode: Some("definition"),
            query: "refund_failure_retry".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/billing.rs",
                Some("refund_failure_retry"),
                None,
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "def_owner",
            category: "definition_owner",
            mode: None,
            query: "Billing.refund_failure_retry".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/billing.rs",
                Some("refund_failure_retry"),
                None,
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "same_name",
            category: "same_name",
            mode: Some("definition"),
            query: "reset".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![
                target(ALPHA, &alpha_sha, "src/reset.rs", Some("reset"), None),
                target(BETA, &beta_sha, "src/reset.rs", Some("reset"), None),
            ],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "error_code",
            category: "error_code",
            mode: Some("token"),
            query: "E_0042_00_07".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![
                target(ALPHA, &alpha_sha, "src/error.rs", None, Some(error_line)),
                target(ALPHA, &alpha_sha, "src/logs/app.log", None, Some(log_line)),
                target(
                    BETA,
                    &beta_sha,
                    "src/error_beta.rs",
                    None,
                    Some(beta_error_line),
                ),
            ],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "full_signature",
            category: "full_signature",
            mode: Some("literal"),
            query: "pub fn settle_refund(&self, amount: u32) -> bool {".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/billing.rs",
                None,
                Some(eval::line_of(&corpus.alpha_billing, "pub fn settle_refund")),
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "truncated_signature",
            category: "truncated_signature",
            mode: Some("literal"),
            query: "ettle_refund(&self, amount: u32) -> bool {".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/billing.rs",
                None,
                Some(eval::line_of(&corpus.alpha_billing, "pub fn settle_refund")),
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "partial_identifier",
            category: "partial_identifier",
            mode: Some("literal"),
            query: "lient.ref".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(ALPHA, &alpha_sha, "src/caller.rs", None, Some(2))],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "chinese",
            category: "chinese_question",
            mode: None,
            query: "退款失败如何重试".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![
                target(
                    ALPHA,
                    &alpha_sha,
                    "src/billing.rs",
                    None,
                    Some(billing_line),
                ),
                target(
                    BETA,
                    &beta_sha,
                    "src/refund.rs",
                    None,
                    Some(beta_refund_line),
                ),
            ],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "prefer_impl",
            category: "test_preference",
            mode: Some("words"),
            query: "reconcile refund retry".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: Some("implementation"),
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/reconcile.rs",
                None,
                Some(reconcile_line),
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "prefer_tests",
            category: "test_preference",
            mode: Some("words"),
            query: "reconcile refund retry".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: Some("tests"),
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "tests/reconcile_test.rs",
                None,
                Some(reconcile_test_line),
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "logs",
            category: "logs",
            mode: Some("token"),
            query: "job_7f3a9c".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: vec![target(
                ALPHA,
                &alpha_sha,
                "src/logs/app.log",
                None,
                Some(log_line),
            )],
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "no_results",
            category: "no_result",
            mode: None,
            query: "ZZZ_NO_SUCH_SYMBOL_42".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: Vec::new(),
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "unsupported_short",
            category: "unsupported",
            mode: Some("literal"),
            query: "ab".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: Vec::new(),
            scan_repos: None,
            scan_only: false,
        },
        QuerySpec {
            id: "split_probe",
            category: "split_probe",
            mode: Some("literal"),
            query: "SPLIT_ALPHA_BOUNDARY\nCONTINUATION_MARKER\nEND_MARKER".into(),
            repos: Vec::new(),
            lang: None,
            path_prefix: None,
            prefer: None,
            k: 8,
            targets: Vec::new(),
            scan_repos: Some(vec![ALPHA.to_owned()]),
            scan_only: true,
        },
    ]
}

fn query_by_id<'a>(queries: &'a [QuerySpec], id: &str) -> &'a QuerySpec {
    queries
        .iter()
        .find(|q| q.id == id)
        .unwrap_or_else(|| panic!("query {id}"))
}

#[derive(Clone, Debug)]
struct GrepPages {
    pages: Vec<Value>,
    text: String,
    resolved_commit: String,
    nexts: Vec<String>,
}

impl GrepPages {
    fn matches(&self) -> usize {
        self.text.lines().count()
    }
}

async fn grep_pages_http(
    server: std::net::SocketAddr,
    token: &str,
    repo: &str,
    pattern: &str,
    max_results: u32,
) -> GrepPages {
    let mut body = json!({
        "repo": repo,
        "pattern": pattern,
        "fixed_string": true,
        "max_results": max_results,
    });
    let mut pages = Vec::new();
    let mut nexts = Vec::new();
    let mut text = String::new();
    loop {
        let (status, page) =
            eval::http_json(server, "POST", "/v1/grep", Some(token), Some(&body)).await;
        assert_eq!(status, 200, "grep http: {page}");
        text.push_str(page["text"].as_str().unwrap_or_default());
        let next = page["next"].as_str().map(str::to_owned);
        pages.push(page);
        if let Some(next) = next {
            nexts.push(next.clone());
            body = json!({"cursor": next});
            assert!(pages.len() < 100, "cursor does not advance");
        } else {
            break;
        }
    }
    let resolved_commit = pages
        .first()
        .and_then(|p| p["resolved_commit"].as_str())
        .unwrap_or_default()
        .to_owned();
    GrepPages {
        pages,
        text,
        resolved_commit,
        nexts,
    }
}

fn grep_pages_cli(
    server: std::net::SocketAddr,
    token: &str,
    home: &Path,
    repo: &str,
    pattern: &str,
    max_results: u32,
) -> GrepPages {
    let max = max_results.to_string();
    let mut args: Vec<String> = vec![
        "--json".into(),
        "grep".into(),
        repo.into(),
        pattern.into(),
        "-F".into(),
        "--max-results".into(),
        max,
    ];
    let mut pages = Vec::new();
    let mut nexts = Vec::new();
    let mut text = String::new();
    loop {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = eval::run_cli(server, token, &refs, home);
        assert_eq!(out.code, Some(0), "cli grep: {}", out.stderr);
        let page: Value = serde_json::from_str(&out.stdout).unwrap();
        text.push_str(page["text"].as_str().unwrap_or_default());
        let next = page["next"].as_str().map(str::to_owned);
        pages.push(page);
        if let Some(next) = next {
            nexts.push(next.clone());
            args = vec!["--json".into(), "grep".into(), "--cursor".into(), next];
            assert!(pages.len() < 100, "cursor does not advance");
        } else {
            break;
        }
    }
    let resolved_commit = pages
        .first()
        .and_then(|p| p["resolved_commit"].as_str())
        .unwrap_or_default()
        .to_owned();
    GrepPages {
        pages,
        text,
        resolved_commit,
        nexts,
    }
}

async fn grep_pages_mcp(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    repo: &str,
    pattern: &str,
    max_results: u32,
) -> GrepPages {
    let mut args = json!({
        "repo": repo,
        "pattern": pattern,
        "fixed_string": true,
        "max_results": max_results,
    });
    let mut pages = Vec::new();
    let mut nexts = Vec::new();
    let mut text = String::new();
    loop {
        let r = eval::mcp_call(client, "grep", args.clone()).await;
        assert_eq!(r.is_error, Some(false), "{}", eval::mcp_text(&r));
        let page = eval::mcp_structured(&r);
        text.push_str(page["text"].as_str().unwrap_or_default());
        let next = page["next"].as_str().map(str::to_owned);
        pages.push(page);
        if let Some(next) = next {
            nexts.push(next.clone());
            args = json!({"cursor": next});
            assert!(pages.len() < 100, "cursor does not advance");
        } else {
            break;
        }
    }
    let resolved_commit = pages
        .first()
        .and_then(|p| p["resolved_commit"].as_str())
        .unwrap_or_default()
        .to_owned();
    GrepPages {
        pages,
        text,
        resolved_commit,
        nexts,
    }
}

async fn measure_grep_latency(
    server: std::net::SocketAddr,
    token: &str,
    repo: &str,
    rounds: usize,
) -> (f64, f64) {
    let body = json!({
        "repo": repo,
        "pattern": "E_0042_00_07",
        "fixed_string": true,
        "max_results": 1000,
    });
    let mut lat = Vec::with_capacity(rounds);
    let started = Instant::now();
    for _ in 0..rounds {
        let t = Instant::now();
        let (status, r) =
            eval::http_json(server, "POST", "/v1/grep", Some(token), Some(&body)).await;
        assert_eq!(status, 200, "{r}");
        lat.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let wall = started.elapsed().as_secs_f64();
    (percentile(&lat, 0.95), rounds as f64 / wall)
}

async fn client_consistency_check(
    server: std::net::SocketAddr,
    token: &str,
    home: &Path,
    cached_dir: &Path,
    q: &QuerySpec,
) -> Value {
    let body = q.request_value();
    let (status, http_resp) =
        eval::http_json(server, "POST", "/v2/search_code", Some(token), Some(&body)).await;
    assert_eq!(status, 200, "http client consistency {}: {http_resp}", q.id);
    let cli_args: Vec<String> = {
        let mut a: Vec<String> = vec!["--json".into(), "search".into(), q.query.clone()];
        if let Some(mode) = q.mode {
            a.push("--mode".into());
            a.push(mode.into());
        }
        if let Some(prefer) = q.prefer {
            a.push("--prefer".into());
            a.push(prefer.into());
        }
        a.push("--k".into());
        a.push(q.k.to_string());
        a
    };
    let refs: Vec<&str> = cli_args.iter().map(String::as_str).collect();
    let cli = eval::run_cli(server, token, &refs, home);
    assert_eq!(cli.code, Some(0), "cli search {}: {}", q.id, cli.stderr);
    let cli_json: Value = serde_json::from_str(&cli.stdout).unwrap();
    assert_eq!(cli_json, http_resp, "CLI JSON differs for {}", q.id);

    let mut plain_args: Vec<String> = vec!["search".into(), q.query.clone()];
    if let Some(mode) = q.mode {
        plain_args.push("--mode".into());
        plain_args.push(mode.into());
    }
    if let Some(prefer) = q.prefer {
        plain_args.push("--prefer".into());
        plain_args.push(prefer.into());
    }
    plain_args.push("--k".into());
    plain_args.push(q.k.to_string());
    let refs: Vec<&str> = plain_args.iter().map(String::as_str).collect();
    let cli_plain = eval::run_cli(server, token, &refs, home);
    assert_eq!(cli_plain.code, Some(0), "cli plain {}", cli_plain.stderr);

    let client = eval::mcp_client(server, token).await;
    let mcp = eval::mcp_call(&client, "search_code", body.clone()).await;
    assert_eq!(mcp.is_error, Some(false), "{}", eval::mcp_text(&mcp));
    let mcp_json = eval::mcp_structured(&mcp);
    assert_eq!(mcp_json, http_resp, "MCP structured differs for {}", q.id);
    let mcp_text = eval::mcp_text(&mcp);
    let cli_combined = format!("{}{}", cli_plain.stdout, cli_plain.stderr);
    assert_eq!(
        cli_combined, mcp_text,
        "CLI plain text and MCP text differ for {}",
        q.id
    );

    let mut headers = Vec::new();
    for hit in http_resp["hits"].as_array().unwrap() {
        let header = format!(
            "{} {}:{}-{} {}",
            hit["repo"].as_str().unwrap(),
            hit["path"].as_str().unwrap(),
            hit["start_line"].as_u64().unwrap(),
            hit["end_line"].as_u64().unwrap(),
            hit["resolved_commit"].as_str().unwrap(),
        );
        assert!(
            cli_plain.stdout.contains(&header),
            "CLI missing source {header}"
        );
        assert!(mcp_text.contains(&header), "MCP missing source {header}");
        headers.push(header);
    }
    if let Some(hit) = http_resp["hits"].as_array().unwrap().first() {
        let repo = hit["repo"].as_str().unwrap();
        let sha = hit["resolved_commit"].as_str().unwrap();
        let path = hit["path"].as_str().unwrap();
        let start = hit["start_line"].as_u64().unwrap() as u32;
        let end = hit["end_line"].as_u64().unwrap() as u32;
        let read_body = json!({
            "repo": repo, "rev": sha, "path": path,
            "start_line": start, "end_line": end,
        });
        let (rstatus, hread) =
            eval::http_json(server, "POST", "/v1/read", Some(token), Some(&read_body)).await;
        assert_eq!(rstatus, 200, "http readback: {hread}");
        let start_s = start.to_string();
        let end_s = end.to_string();
        let cli_read = eval::run_cli(
            server,
            token,
            &[
                "--json",
                "read",
                repo,
                path,
                "--rev",
                sha,
                "--start-line",
                &start_s,
                "--end-line",
                &end_s,
            ],
            home,
        );
        assert_eq!(cli_read.code, Some(0), "cli readback: {}", cli_read.stderr);
        let cli_read_json: Value = serde_json::from_str(&cli_read.stdout).unwrap();
        let mcp_read = eval::mcp_call(&client, "read", read_body).await;
        assert_eq!(
            mcp_read.is_error,
            Some(false),
            "{}",
            eval::mcp_text(&mcp_read)
        );
        let mcp_read_json = eval::mcp_structured(&mcp_read);
        assert_eq!(cli_read_json, hread, "CLI readback differs");
        assert_eq!(mcp_read_json, hread, "MCP readback differs");
        let git = eval::git_lines(&eval::cached_bare(cached_dir, repo), sha, path);
        let expected = git[start as usize - 1..end as usize].concat();
        assert_eq!(
            readback_lines(hread["text"].as_str().unwrap()),
            expected
                .split_inclusive('\n')
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            "HTTP/CLI/MCP readback differs from Git for {repo} {path}"
        );
    }
    client.cancel().await.unwrap();
    json!({
        "query": q.query,
        "hits": http_resp["hits"].as_array().map_or(0, Vec::len),
        "route": http_resp["diagnostics"]["route"],
        "sources": headers,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "evaluation harness: run in release with --ignored --nocapture --test-threads=1"]
async fn two_repo_verification() {
    let out_dir = eval::write_eval_output("two_repo_start", &json!({"status": "running"}));
    println!(
        "env harness=two_repo scenario=small_two_repo seed={SYNTH_SEED} \
         command=\"cargo test --release --locked -p gitfard --features search-eval --test search_eval -- --ignored --nocapture --test-threads=1\""
    );
    println!("env {}", eval::hardware_summary());
    println!("env out_dir={}", out_dir.display());

    let spec_disabled = base_spec(false, None, &[ALPHA, BETA]);
    let no_repos: support::Repos<'_> = &[];
    let mut fx = Fixture::new(no_repos, spec_disabled);
    let root = fx.tmp.path().to_path_buf();
    let (alpha_files, beta_files, noise_files) = small_files();
    let alpha_sha = eval::init_upstream_repo(&root, ALPHA, &alpha_files);
    let beta_sha = eval::init_upstream_repo(&root, BETA, &beta_files);
    let noise_sha = eval::init_upstream_repo(&root, NOISE, &noise_files);
    let mut shas = BTreeMap::new();
    shas.insert(ALPHA.to_owned(), alpha_sha.clone());
    shas.insert(BETA.to_owned(), beta_sha);
    shas.insert(NOISE.to_owned(), noise_sha);
    for (repo, files) in [
        (ALPHA, &alpha_files),
        (BETA, &beta_files),
        (NOISE, &noise_files),
    ] {
        println!(
            "manifest repo={repo} commit={} files={} bytes={}",
            shas[repo],
            files.len(),
            files.iter().map(|(_, d)| d.len()).sum::<usize>()
        );
    }
    let corpus = SmallCorpus {
        shas: shas.clone(),
        alpha_billing: String::from_utf8(
            alpha_files
                .iter()
                .find(|(p, _)| p == "src/billing.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        alpha_logs: String::from_utf8(
            alpha_files
                .iter()
                .find(|(p, _)| p == "src/logs/app.log")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        beta_refund: String::from_utf8(
            beta_files
                .iter()
                .find(|(p, _)| p == "src/refund.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        alpha_reconcile: String::from_utf8(
            alpha_files
                .iter()
                .find(|(p, _)| p == "src/reconcile.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        alpha_reconcile_test: String::from_utf8(
            alpha_files
                .iter()
                .find(|(p, _)| p == "tests/reconcile_test.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        alpha_error: String::from_utf8(
            alpha_files
                .iter()
                .find(|(p, _)| p == "src/error.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
        beta_error: String::from_utf8(
            beta_files
                .iter()
                .find(|(p, _)| p == "src/error_beta.rs")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap(),
    };
    let queries = build_small_queries(&corpus);
    let home = root.join("cli-home");
    std::fs::create_dir_all(&home).unwrap();

    let server = eval::start_server(fx.config.clone(), fx.cache.clone()).await;
    let scoped_ctx = TokenCtx {
        token_id: SCOPED_ID.into(),
        scope: Some(vec![ALPHA.into(), BETA.into()]),
    };

    // Warm all three upstreams while search is disabled (clone only).
    for repo in [ALPHA, BETA, NOISE] {
        let (status, r) = eval::http_json(
            server.api,
            "POST",
            "/v1/list",
            Some(GOOD_TOKEN),
            Some(&json!({"repo": repo})),
        )
        .await;
        assert_eq!(status, 200, "warm {repo}: {r}");
    }
    let (status, status_before) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(status_before["search"]["state"], "disabled");

    // Single-repo grep baseline before enabling search.
    let pattern = "E_0042_00_07";
    let grep_http_before = grep_pages_http(server.api, GOOD_TOKEN, ALPHA, pattern, 2).await;
    let grep_cli_before = grep_pages_cli(server.api, GOOD_TOKEN, &home, ALPHA, pattern, 2);
    let mcp = eval::mcp_client(server.api, GOOD_TOKEN).await;
    let grep_mcp_before = grep_pages_mcp(&mcp, ALPHA, pattern, 2).await;
    mcp.cancel().await.unwrap();
    assert_eq!(
        grep_http_before.pages, grep_cli_before.pages,
        "grep HTTP/CLI pages"
    );
    assert_eq!(
        grep_http_before.pages, grep_mcp_before.pages,
        "grep HTTP/MCP pages"
    );
    assert!(
        grep_http_before.pages.len() >= 2,
        "baseline grep must exercise continuation: {:?}",
        grep_http_before.pages
    );
    assert_eq!(
        grep_http_before.nexts.len(),
        grep_http_before.pages.len() - 1,
        "each truncated page must carry a continuation cursor"
    );
    let (grep_p95_before, grep_rps_before) =
        measure_grep_latency(server.api, GOOD_TOKEN, ALPHA, 20).await;
    println!(
        "grep phase=before_search matches={} pages={} text_bytes={} p95_ms={:.3} rps={:.1}",
        grep_http_before.matches(),
        grep_http_before.pages.len(),
        grep_http_before.text.len(),
        grep_p95_before,
        grep_rps_before
    );

    // Enable search, trigrams off: first build.
    let spec_off = base_spec(false, Some(&[ALPHA, BETA, NOISE]), &[ALPHA, BETA]);
    let t0 = Instant::now();
    fx.reload(spec_off.clone());
    fx.cache.search_index().wait_idle().await;
    let build_off_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (status, off_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(off_status["search"]["state"], "ready", "{off_status}");
    let off_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    let off_generation = off_summary.generation.clone().unwrap();
    println!(
        "build build=off duration_ms={:.3} state={} configured_repos={} indexed_repos={} \
         ready_repos={} lagging_repos={} not_ready_repos={} files={} segments={} bytes={} \
         skipped={:?} active_bytes={} rollback_available={}",
        build_off_ms,
        off_summary.state,
        off_summary.configured_repos,
        off_summary.indexed_repos,
        off_summary.ready_repos,
        off_summary.lagging_repos,
        off_summary.not_ready_repos,
        off_summary.files,
        off_summary.segments,
        off_summary.bytes,
        off_summary.skipped,
        off_summary.index_bytes.active,
        off_summary.rollback_available,
    );
    let (_, metrics_text) = eval::admin_text(server.admin, "/metrics").await;
    assert!(
        metrics_text.contains("gitfar_search_state{state=\"ready\"} 1"),
        "admin metrics must expose ready state"
    );

    let mut raw_cache = RawScanCache::default();
    let allowed_scoped: BTreeSet<String> =
        [ALPHA.to_owned(), BETA.to_owned()].into_iter().collect();

    // Quality measurement, off build, scoped caller (noise unauthorized).
    let outcomes_off = measure_quality(
        server.api,
        SCOPED_TOKEN,
        &scoped_ctx,
        &fx.config,
        &fx.cache,
        &queries,
    )
    .await;
    let metrics_off = summarize(&outcomes_off, &queries);
    print_metrics("build=off scope=scoped", &metrics_off);
    let breakdowns_off = print_breakdowns("off", &outcomes_off, &queries);
    for id in [
        "def_refund",
        "def_owner",
        "same_name",
        "error_code",
        "chinese",
        "logs",
    ] {
        let o = outcomes_off
            .iter()
            .find(|o| queries[o.spec].id == id)
            .unwrap();
        assert_eq!(o.status, 200, "{id}: {:?}", o.raw_response);
        assert!(!o.hits.is_empty(), "{id} must hit on the off build");
    }
    let chinese_off = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "chinese")
        .unwrap();
    assert_eq!(chinese_off.route.as_deref(), Some("words"));
    assert!(
        chinese_off
            .warnings
            .iter()
            .any(|w| w == "glossary_concepts_only"),
        "Chinese question must record glossary fallback: {:?}",
        chinese_off.warnings
    );
    let verify_off = verify_outcomes(
        &outcomes_off,
        &queries,
        server.api,
        SCOPED_TOKEN,
        &fx.cache_dir,
        &shas,
        &allowed_scoped,
        true,
        &mut raw_cache,
    )
    .await;
    println!("verify build=off {:?}", verify_off);
    assert_eq!(verify_off.verbatim_false_positives, 0);
    assert_eq!(verify_off.authz_violations, 0);
    assert_eq!(verify_off.wrong_sha, 0);
    assert_eq!(verify_off.coordinate_mismatches, 0);
    assert_eq!(verify_off.protocol_violations, 0);
    let unsupported_off = outcomes_off.iter().filter(|o| is_unsupported(o)).count();
    println!("outcomes build=off unsupported_requests={unsupported_off}");
    let off_error_code = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "error_code")
        .unwrap();
    assert!(off_error_code.hits.iter().all(|h| h.repo != NOISE));

    // Unauthorized distractor visibility & error handling across HTTP/CLI/MCP.
    let noise_body = query_by_id(&queries, "error_code").request_value();
    let (g_status, global_resp) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&noise_body),
    )
    .await;
    assert_eq!(g_status, 200, "{global_resp}");
    let global_hits = global_resp["hits"].as_array().unwrap();
    let global_noise = global_hits.iter().filter(|h| h["repo"] == NOISE).count();
    assert!(
        global_noise > 0,
        "high-score distractor must be indexed and visible to global caller: {global_resp}"
    );
    let scoped_resp = &off_error_code.raw_response;
    let scoped_noise = scoped_resp["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["repo"] == NOISE)
        .count();
    assert_eq!(scoped_noise, 0, "{scoped_resp}");
    let explicit_noise = json!({"query": "E_0042_00_07", "repos": [NOISE]});
    let (e_status, e_resp) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&explicit_noise),
    )
    .await;
    assert_eq!(e_status, 404, "{e_resp}");
    assert_eq!(e_resp["error"]["code"], "not_found");
    let cli_denied = eval::run_cli(
        server.api,
        SCOPED_TOKEN,
        &["--json", "search", "E_0042_00_07", "--repo", NOISE],
        &home,
    );
    assert_eq!(cli_denied.code, Some(3), "{}", cli_denied.stderr);
    assert!(cli_denied.stderr.contains("not_found"));
    let mcp = eval::mcp_client(server.api, SCOPED_TOKEN).await;
    let mcp_denied = eval::mcp_call(&mcp, "search_code", explicit_noise.clone()).await;
    assert_eq!(mcp_denied.is_error, Some(true));
    assert!(eval::mcp_text(&mcp_denied).starts_with("not_found:"));
    mcp.cancel().await.unwrap();
    println!(
        "authz scenario=unauthorized_distractor global_hits={} global_noise_hits={} \
         scoped_hits={} scoped_noise_hits={} explicit_status={} cli_exit={:?}",
        global_hits.len(),
        global_noise,
        scoped_resp["hits"].as_array().unwrap().len(),
        scoped_noise,
        e_status,
        cli_denied.code
    );

    // Three-client consistency: token identifier and one literal query.
    let error_q = query_by_id(&queries, "error_code");
    let clients_token_scoped =
        client_consistency_check(server.api, SCOPED_TOKEN, &home, &fx.cache_dir, error_q).await;
    let clients_token_global =
        client_consistency_check(server.api, GOOD_TOKEN, &home, &fx.cache_dir, error_q).await;
    assert_eq!(clients_token_global["hits"], json!(global_hits.len()));
    // Verify read-back at the same SHA for every error_code hit against Git content.
    let error_hits = parse_hits(&off_error_code.raw_response);
    for hit in &error_hits {
        let lines = eval::git_lines(
            &eval::cached_bare(&fx.cache_dir, &hit.repo),
            &hit.resolved_commit,
            &hit.path,
        );
        let expected: String = lines[hit.start_line as usize - 1..hit.end_line as usize].concat();
        let (status, read) = eval::http_json(
            server.api,
            "POST",
            "/v1/read",
            Some(SCOPED_TOKEN),
            Some(&json!({
                "repo": hit.repo, "rev": hit.resolved_commit, "path": hit.path,
                "start_line": hit.start_line, "end_line": hit.end_line,
            })),
        )
        .await;
        assert_eq!(status, 200, "{read}");
        assert_eq!(read["resolved_commit"], json!(hit.resolved_commit));
        assert_eq!(
            readback_lines(read["text"].as_str().unwrap()),
            expected
                .split_inclusive('\n')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }
    println!(
        "clients token_scoped_hits={} token_global_hits={} sources_consistent=true readback_hits_verified={}",
        clients_token_scoped["hits"],
        clients_token_global["hits"],
        error_hits.len()
    );

    // Enable trigrams: side-by-side rebuild on the same commits and query set.
    let spec_on = base_spec(true, Some(&[ALPHA, BETA, NOISE]), &[ALPHA, BETA]);
    let t0 = Instant::now();
    fx.reload(spec_on.clone());
    fx.cache.search_index().wait_idle().await;
    let build_on_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (status, on_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(on_status["search"]["state"], "ready", "{on_status}");
    let on_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert!(on_summary.has_trigrams);
    assert_ne!(on_summary.generation, off_summary.generation);
    assert!(on_summary.rollback_available);
    assert!(
        on_summary.index_bytes.active > off_summary.index_bytes.active,
        "trigram build must use more index bytes"
    );
    println!(
        "build build=on duration_ms={:.3} state={} configured_repos={} indexed_repos={} \
         ready_repos={} files={} segments={} bytes={} skipped={:?} active_bytes={} \
         rollback_bytes={} rollback_available={}",
        build_on_ms,
        on_summary.state,
        on_summary.configured_repos,
        on_summary.indexed_repos,
        on_summary.ready_repos,
        on_summary.files,
        on_summary.segments,
        on_summary.bytes,
        on_summary.skipped,
        on_summary.index_bytes.active,
        on_summary.index_bytes.rollback,
        on_summary.rollback_available,
    );
    let outcomes_on = measure_quality(
        server.api,
        SCOPED_TOKEN,
        &scoped_ctx,
        &fx.config,
        &fx.cache,
        &queries,
    )
    .await;
    let metrics_on = summarize(&outcomes_on, &queries);
    print_metrics("build=on scope=scoped", &metrics_on);
    let breakdowns_on = print_breakdowns("on", &outcomes_on, &queries);
    for id in [
        "def_refund",
        "def_owner",
        "same_name",
        "error_code",
        "chinese",
        "logs",
    ] {
        let o = outcomes_on
            .iter()
            .find(|o| queries[o.spec].id == id)
            .unwrap();
        assert_eq!(o.status, 200, "{id}: {:?}", o.raw_response);
        assert!(!o.hits.is_empty(), "{id} must hit on the on build");
    }
    let chinese_on = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "chinese")
        .unwrap();
    assert_eq!(chinese_on.route.as_deref(), Some("words"));
    assert!(
        chinese_on
            .warnings
            .iter()
            .any(|w| w == "glossary_concepts_only"),
        "Chinese question must record glossary fallback: {:?}",
        chinese_on.warnings
    );
    raw_cache.readbacks.clear();
    let verify_on = verify_outcomes(
        &outcomes_on,
        &queries,
        server.api,
        SCOPED_TOKEN,
        &fx.cache_dir,
        &shas,
        &allowed_scoped,
        true,
        &mut raw_cache,
    )
    .await;
    println!("verify build=on {:?}", verify_on);
    assert_eq!(verify_on.verbatim_false_positives, 0);
    assert_eq!(verify_on.authz_violations, 0);
    assert_eq!(verify_on.wrong_sha, 0);
    assert_eq!(verify_on.coordinate_mismatches, 0);
    assert_eq!(verify_on.protocol_violations, 0);

    let literal_q = query_by_id(&queries, "full_signature");
    let clients_literal =
        client_consistency_check(server.api, SCOPED_TOKEN, &home, &fx.cache_dir, literal_q).await;
    println!(
        "clients literal_sources_consistent=true literal_sources={}",
        clients_literal["sources"].as_array().map_or(0, Vec::len)
    );

    // Grep after enabling search (and trigram build): matches/order/count/continuation unchanged.
    let grep_http_after = grep_pages_http(server.api, GOOD_TOKEN, ALPHA, pattern, 2).await;
    let grep_cli_after = grep_pages_cli(server.api, GOOD_TOKEN, &home, ALPHA, pattern, 2);
    let mcp = eval::mcp_client(server.api, GOOD_TOKEN).await;
    let grep_mcp_after = grep_pages_mcp(&mcp, ALPHA, pattern, 2).await;
    mcp.cancel().await.unwrap();
    assert_eq!(grep_http_before.pages, grep_http_after.pages);
    assert_eq!(grep_http_after.pages, grep_cli_after.pages);
    assert_eq!(grep_http_after.pages, grep_mcp_after.pages);
    assert_eq!(
        grep_http_before.resolved_commit,
        grep_http_after.resolved_commit
    );
    let (grep_p95_after, grep_rps_after) =
        measure_grep_latency(server.api, GOOD_TOKEN, ALPHA, 20).await;
    println!(
        "grep phase=after_search_trigrams matches={} pages={} text_bytes={} identical=true p95_ms={:.3} rps={:.1}",
        grep_http_after.matches(),
        grep_http_after.pages.len(),
        grep_http_after.text.len(),
        grep_p95_after,
        grep_rps_after
    );

    // Authorization tightening: drop the distractor and narrow the scoped token to ALPHA.
    let spec_tight = base_spec(true, Some(&[ALPHA, BETA]), &[ALPHA]);
    fx.reload(spec_tight.clone());
    fx.cache.search_index().wait_idle().await;
    let (status, tight_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(tight_status["search"]["state"], "ready", "{tight_status}");
    let tight_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert_eq!(tight_summary.configured_repos, 2);
    assert_eq!(tight_summary.indexed_repos, 2);
    assert_eq!(tight_summary.not_ready_repos, 0);
    let tight_scoped_ctx = TokenCtx {
        token_id: SCOPED_ID.into(),
        scope: Some(vec![ALPHA.into()]),
    };
    let reset_q = query_by_id(&queries, "same_name");
    let reset_body = reset_q.request_value();
    let (st, tight_scoped_reset) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&reset_body),
    )
    .await;
    assert_eq!(st, 200, "{tight_scoped_reset}");
    let scoped_reset_repos: BTreeSet<&str> = tight_scoped_reset["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["repo"].as_str().unwrap())
        .collect();
    assert_eq!(
        scoped_reset_repos,
        BTreeSet::from([ALPHA]),
        "{tight_scoped_reset}"
    );
    let (st, tight_global_reset) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&reset_body),
    )
    .await;
    assert_eq!(st, 200, "{tight_global_reset}");
    let global_reset_repos: BTreeSet<&str> = tight_global_reset["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["repo"].as_str().unwrap())
        .collect();
    assert_eq!(global_reset_repos, BTreeSet::from([ALPHA, BETA]));
    let (denied_beta_status, denied_beta) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&json!({"query": "reset", "mode": "definition", "repos": [BETA]})),
    )
    .await;
    assert_eq!(denied_beta_status, 404, "{denied_beta}");
    let (st, tight_global_error) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&noise_body),
    )
    .await;
    assert_eq!(st, 200, "{tight_global_error}");
    assert!(tight_global_error["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["repo"] != NOISE));
    let _ = tight_global_error;
    println!(
        "scenario=auth_tightening scoped_reset_repos={:?} global_reset_repos={:?} \
         explicit_denied_status={} indexed_repos={} configured_repos={}",
        scoped_reset_repos,
        global_reset_repos,
        denied_beta_status,
        tight_summary.indexed_repos,
        tight_summary.configured_repos
    );

    // Incremental publication: local head moves before reconcile (lag), then publishes.
    let incremental_content = "pub fn incremental_new_symbol() {\n    \
        let refund_retry = \"INCREMENTAL_WORD_12\";\n}\n"
        .to_owned();
    let new_sha = eval::commit_and_push(
        &root,
        ALPHA,
        &[(
            "src/incremental.rs".into(),
            Some(incremental_content.into_bytes()),
        )],
        "incremental eval",
    );
    eval::sync_cached_bare(&fx.cache_dir, ALPHA, &root, &new_sha);
    let inc_body = json!({"query": "INCREMENTAL_WORD_12", "mode": "token"});
    let (st, before_publish) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&inc_body),
    )
    .await;
    assert_eq!(st, 200, "{before_publish}");
    assert_eq!(
        before_publish["diagnostics"]["coverage"], "partial",
        "{before_publish}"
    );
    assert_eq!(before_publish["hits"], json!([]), "{before_publish}");
    let old_error_q = json!({"query": "E_0042_00_07", "mode": "token"});
    let (st, old_view) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&old_error_q),
    )
    .await;
    assert_eq!(st, 200, "{old_view}");
    assert_eq!(old_view["diagnostics"]["coverage"], "partial", "{old_view}");
    let alpha_old_hit = old_view["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["repo"] == ALPHA)
        .unwrap();
    assert_eq!(alpha_old_hit["resolved_commit"], json!(shas[ALPHA]));
    let t0 = Instant::now();
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let publish_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (status, inc_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(inc_status["search"]["state"], "ready", "{inc_status}");
    let (st, after_publish) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&inc_body),
    )
    .await;
    assert_eq!(st, 200, "{after_publish}");
    assert_eq!(
        after_publish["diagnostics"]["coverage"], "ready",
        "{after_publish}"
    );
    let inc_hit = &after_publish["hits"][0];
    assert_eq!(inc_hit["repo"], ALPHA);
    assert_eq!(inc_hit["resolved_commit"], json!(new_sha));
    let git_lines = eval::git_lines(
        &eval::cached_bare(&fx.cache_dir, ALPHA),
        &new_sha,
        "src/incremental.rs",
    );
    let expected: String = git_lines[inc_hit["start_line"].as_u64().unwrap() as usize - 1
        ..inc_hit["end_line"].as_u64().unwrap() as usize]
        .concat();
    assert_eq!(inc_hit["snippet"], expected);
    let (st, unchanged_after) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&old_error_q),
    )
    .await;
    assert_eq!(st, 200, "{unchanged_after}");
    assert_eq!(unchanged_after["diagnostics"]["coverage"], "ready");
    let alpha_new_hit = unchanged_after["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["repo"] == ALPHA)
        .unwrap();
    assert_eq!(alpha_new_hit["resolved_commit"], json!(new_sha));
    shas.insert(ALPHA.to_owned(), new_sha.clone());
    println!(
        "scenario=incremental old_commit={} new_commit={} lag_before_publish_coverage=partial \
         lag_after_publish_coverage=ready publish_ms={:.3} unchanged_file_follows_new_commit=true",
        alpha_sha, new_sha, publish_ms
    );

    // Rollback to the retained no-trigram generation; auth tightening and incremental
    // publication must still apply.
    assert!(
        !fx.cache_dir.join("search.manifest.json").exists(),
        "generations must be derived from the search link and directories"
    );
    let generations = complete_generations(&fx.cache_dir);
    assert_eq!(generations.len(), 2, "{generations:?}");
    let active_link = std::fs::read_link(fx.cache_dir.join("search")).unwrap();
    let active_generation = active_link
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let previous_generation = generations
        .into_iter()
        .find(|g| g != &active_generation)
        .expect("retained rollback generation");
    assert_eq!(previous_generation, off_generation);
    let src = std::fs::read_to_string(&fx.config_path).unwrap();
    let updated = src.replace("trigrams = true", "trigrams = false");
    assert_ne!(src, updated, "config must contain explicit trigrams option");
    std::fs::write(&fx.config_path, updated).unwrap();
    fx.config.reload().unwrap();
    server.stop().await;
    let fx = fx
        .reopen_cache_after(|cache_dir| {
            let link = cache_dir.join("search");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(format!("search.generations/{previous_generation}"), &link)
                .unwrap();
            let _ = std::fs::remove_file(cache_dir.join("search.manifest.json"));
        })
        .await;
    fx.cache.refresh(ALPHA, None).await;
    fx.cache.refresh(BETA, None).await;
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let server = eval::start_server(fx.config.clone(), fx.cache.clone()).await;
    let (status, rolled_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(status, 200);
    assert_eq!(rolled_status["search"]["state"], "ready", "{rolled_status}");
    let rolled_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert_eq!(
        rolled_summary.generation.as_deref(),
        Some(previous_generation.as_str())
    );
    assert!(!rolled_summary.has_trigrams);
    assert_eq!(rolled_summary.indexed_repos, 2);
    assert_eq!(rolled_summary.not_ready_repos, 0);
    assert!(
        !fx.cache_dir.join("search.manifest.json").exists(),
        "restart recovery must not recreate a manifest"
    );
    assert_eq!(
        complete_generations(&fx.cache_dir),
        vec![previous_generation.clone(), active_generation.clone()],
        "manual link rollback must retain the original active generation as the new rollback"
    );
    // Scoped token still only sees ALPHA; beta explicitly denied; distractor stays gone.
    let (st, rolled_scoped_reset) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&reset_body),
    )
    .await;
    assert_eq!(st, 200, "{rolled_scoped_reset}");
    let rolled_scoped_repos: BTreeSet<&str> = rolled_scoped_reset["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["repo"].as_str().unwrap())
        .collect();
    assert_eq!(
        rolled_scoped_repos,
        BTreeSet::from([ALPHA]),
        "{rolled_scoped_reset}"
    );
    let (rolled_denied_beta_status, rolled_denied_beta) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&json!({"query": "reset", "mode": "definition", "repos": [BETA]})),
    )
    .await;
    assert_eq!(rolled_denied_beta_status, 404, "{rolled_denied_beta}");
    let (st, rolled_global_error) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&noise_body),
    )
    .await;
    assert_eq!(st, 200, "{rolled_global_error}");
    assert!(rolled_global_error["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["repo"] != NOISE));
    // The rolled-back generation is updated to the committed head before serving.
    let (st, rolled_inc) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&inc_body),
    )
    .await;
    assert_eq!(st, 200, "{rolled_inc}");
    assert_eq!(
        rolled_inc["diagnostics"]["coverage"], "ready",
        "{rolled_inc}"
    );
    assert_eq!(rolled_inc["hits"][0]["resolved_commit"], json!(new_sha));
    let (st, rolled_trunc) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&query_by_id(&queries, "truncated_signature").request_value()),
    )
    .await;
    assert_eq!(st, 200, "{rolled_trunc}");
    let rolled_trunc_hits = rolled_trunc["hits"].as_array().unwrap().len();
    let (st, rolled_partial) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&query_by_id(&queries, "partial_identifier").request_value()),
    )
    .await;
    assert_eq!(st, 400, "{rolled_partial}");
    assert_eq!(rolled_partial["error"]["code"], "invalid_argument");
    assert!(rolled_partial["error"]["message"]
        .as_str()
        .unwrap()
        .contains("trigram"));
    // After rollback the tight scope token context is only ALPHA; observe path agrees.
    let rolled_obs = gitfard::search::observe(
        &fx.config,
        &fx.cache,
        &tight_scoped_ctx,
        query_by_id(&queries, "same_name").request(),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(&rolled_obs.response).unwrap(),
        rolled_scoped_reset
    );
    println!(
        "scenario=rollback generation={} off_generation={} has_trigrams={} indexed_repos={} \
         scoped_reset_repos={:?} explicit_denied_status={} noise_visible=false \
         incremental_ready=true truncated_hits_after_rollback={} partial_error_code_after_rollback={}",
        previous_generation,
        off_generation,
        rolled_summary.has_trigrams,
        rolled_summary.indexed_repos,
        rolled_scoped_repos,
        rolled_denied_beta_status,
        rolled_trunc_hits,
        rolled_partial["error"]["code"]
    );

    let unsupported_on = outcomes_on.iter().filter(|o| is_unsupported(o)).count();
    let truncated_off = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "truncated_signature")
        .unwrap()
        .hits
        .len();
    let truncated_on = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "truncated_signature")
        .unwrap()
        .hits
        .len();
    let partial_off_unsupported = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "partial_identifier")
        .map(is_unsupported)
        .unwrap_or(false);
    let partial_on_hits = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "partial_identifier")
        .unwrap()
        .hits
        .len();
    assert_eq!(
        truncated_off, 0,
        "off build must miss the truncated signature target"
    );
    assert!(
        truncated_on > truncated_off,
        "trigram build must find the truncated signature target"
    );
    assert!(partial_off_unsupported);
    assert!(partial_on_hits > 0);
    assert!(metrics_off.literal_truncations > 0);
    assert_eq!(metrics_on.literal_truncations, 0);
    println!(
        "compare scenario=two_repo unsupported_requests_off={} unsupported_requests_on={} \
         truncated_hits_off={} truncated_hits_on={} partial_off_unsupported={} partial_on_hits={} \
         index_bytes_off={} index_bytes_on={} grep_p95_ms_before={:.3} grep_p95_ms_after={:.3}",
        unsupported_off,
        unsupported_on,
        truncated_off,
        truncated_on,
        partial_off_unsupported,
        partial_on_hits,
        off_summary.index_bytes.active,
        on_summary.index_bytes.active,
        grep_p95_before,
        grep_p95_after
    );

    let verdict_failures = verify_off.verbatim_false_positives
        + verify_off.wrong_sha
        + verify_off.coordinate_mismatches
        + verify_off.authz_violations
        + verify_off.protocol_violations
        + verify_on.verbatim_false_positives
        + verify_on.wrong_sha
        + verify_on.coordinate_mismatches
        + verify_on.authz_violations
        + verify_on.protocol_violations;
    println!(
        "verdict scenario=two_repo result={} failures={} authz_violations=0 verbatim_false_positives=0 \
         wrong_sha=0 coordinate_mismatches=0 protocol_regression=0 grep_regression=0 \
         rollback_authz_regression=0",
        if verdict_failures == 0 { "PASS" } else { "FAIL" },
        verdict_failures
    );
    assert_eq!(verdict_failures, 0);

    println!(
        "real_sample status=not_run reason=no_real_labeled_corpus_supplied \
         table=separate_from_synthetic format=research/tantivy-search-evaluation.md#真实样本输入格式"
    );
    let summary = json!({
        "scenario": "two_repo",
        "seed": SYNTH_SEED,
        "fixture": {
            "repos": [ALPHA, BETA, NOISE],
            "initial_shas": shas,
        },
        "env": eval::hardware_summary(),
        "config": {
            "glossary": {"refund": ["退款"], "retry": ["重试"]},
            "tokens": ["global", "scoped(alpha,beta -> alpha after tightening)"],
            "trigrams": {"off": "trigrams=false", "on": "trigrams=true", "rollback": "trigrams=false"},
            "k": 8,
        },
        "build": {
            "off": {
                "duration_ms": build_off_ms,
                "summary": off_summary,
                "metrics": metrics_off,
                "breakdowns": breakdowns_off,
            },
            "on": {
                "duration_ms": build_on_ms,
                "summary": on_summary,
                "metrics": metrics_on,
                "breakdowns": breakdowns_on,
            },
        },
        "verify": {"off": verify_off, "on": verify_on},
        "grep": {
            "before": {"matches": grep_http_before.matches(), "pages": grep_http_before.pages.len(),
                       "p95_ms": grep_p95_before, "rps": grep_rps_before},
            "after": {"matches": grep_http_after.matches(), "pages": grep_http_after.pages.len(),
                      "p95_ms": grep_p95_after, "rps": grep_rps_after, "identical": true},
        },
        "incremental": {"old_commit": alpha_sha, "new_commit": new_sha, "publish_ms": publish_ms},
        "rollback": {"generation": previous_generation, "has_trigrams": rolled_summary.has_trigrams,
                     "indexed_repos": rolled_summary.indexed_repos},
        "verdict": {"result": if verdict_failures == 0 { "PASS" } else { "FAIL" },
                    "failures": verdict_failures},
    });
    let dir = eval::write_eval_output("two_repo", &summary);
    println!("out_dir={} file=two_repo.json", dir.display());
    server.stop().await;
}

// ---------------------------------------------------------------------------
// Synthetic 1,000-repository benchmark
// ---------------------------------------------------------------------------

const SYNTH_REPO_COUNT: usize = 1000;
const SYNTH_SCOPE: &str = "example.com/synth";
const SYNTH_RESET_STRIDE: usize = 83;
const SYNTH_RECONCILE_REPOS: [usize; 3] = [100, 250, 777];
const SYNTH_REFUND_REPOS: [usize; 4] = [100, 250, 777, 900];
const SYNTH_ERROR_REPOS: [usize; 6] = [50, 200, 450, 700, 850, 990];
const SYNTH_LOG_REPOS: [usize; 4] = [50, 200, 700, 990];
const SYNTH_CALLER_REPOS: [usize; 6] = [100, 250, 450, 700, 850, 990];
const SYNTH_PREF_REPOS: [usize; 2] = [150, 350];
const SYNTH_PAD_REPOS: usize = 120;
const SYNTH_INCREMENTAL_REPOS: [usize; 24] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
];

fn synth_url(i: usize) -> String {
    format!("{SYNTH_HOST}/repo-{i:04}")
}

fn synth_files(i: usize, rng: &mut eval::Rng) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let lib = format!(
        "pub struct Service{i};\n\
\n\
impl Service{i} {{\n\
    /// Handle one unit of work.\n\
    pub fn handle_{i:04}(&self, amount: u32) -> u32 {{\n\
        let checksum = {};\n\
        amount.wrapping_add(checksum)\n\
    }}\n\
}}\n",
        (rng.next() % 100) as u32
    );
    files.push(("src/lib.rs".into(), lib.into_bytes()));
    let fillers = 1 + (rng.next() % 2) as usize;
    for f in 0..fillers {
        let mut text = String::new();
        let lines = 3 + (rng.next() % 5) as usize;
        for l in 0..lines {
            let word = [
                "alpha", "beta", "gamma", "delta", "omega", "worker", "queue", "ledger",
            ][(rng.next() as usize) % 8];
            text.push_str(&format!("let {word}_{f}_{l} = {};\n", rng.next() % 1000));
        }
        files.push((format!("src/filler_{f}.txt"), text.into_bytes()));
    }
    if i.is_multiple_of(SYNTH_RESET_STRIDE) {
        files.push((
            "src/reset.rs".into(),
            b"pub fn reset_state() -> bool {\n    true\n}\n".to_vec(),
        ));
    }
    if SYNTH_RECONCILE_REPOS.contains(&i) {
        files.push((
            "src/reconcile.rs".into(),
            b"/// Refund the failed payment and retry the batch.\n\
pub fn reconcile_refund_batch() -> u32 {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    refund + retry\n\
}\n"
            .to_vec(),
        ));
    }
    if SYNTH_REFUND_REPOS.contains(&i) {
        files.push((
            "src/refund_flow.rs".into(),
            b"/// Retry the refund when payment fails.\n\
pub fn refund_failure_retry(&self) -> bool {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    refund + retry > 0\n\
}\n"
            .to_vec(),
        ));
    }
    if SYNTH_RECONCILE_REPOS.contains(&i) {
        let mut billing = String::new();
        billing.push_str("// Billing settlement path.\n");
        for l in 0..18 {
            billing.push_str(&format!(
                "// padding context line {l} for length normalization {};\n",
                rng.next() % 10000
            ));
        }
        billing.push_str(
            "pub fn settle_refund(&self, amount: u32) -> bool {\n\
    let refund = amount;\n\
    refund > 0\n\
}\n",
        );
        for l in 0..12 {
            billing.push_str(&format!(
                "// trailing context {l} {};\n",
                rng.next() % 10000
            ));
        }
        files.push(("src/billing.rs".into(), billing.into_bytes()));
    }
    if i < SYNTH_PAD_REPOS {
        files.push((
            "src/pad.rs".into(),
            format!("pub fn compute_{i:04}(&self, amount: u32) -> bool {{ amount > 0 }}\n")
                .into_bytes(),
        ));
    }
    if SYNTH_ERROR_REPOS.contains(&i) {
        files.push((
            "src/errors.rs".into(),
            b"pub const ERROR_CODE: &str = \"E_0042_00_07\";\n".to_vec(),
        ));
    }
    if SYNTH_LOG_REPOS.contains(&i) {
        files.push((
            "src/logs/app.log".into(),
            b"2026-01-02T03:04:05Z INFO worker started\n\
2026-01-02T03:04:06Z ERROR refund job job_7f3a9c failed code E_0042_00_07 retrying\n"
                .to_vec(),
        ));
    }
    if SYNTH_CALLER_REPOS.contains(&i) {
        files.push((
            "src/caller.rs".into(),
            b"fn call() {\n    client.refund(amount);\n}\n".to_vec(),
        ));
    }
    if SYNTH_PREF_REPOS.contains(&i) {
        files.push((
            "src/reconcile.rs".into(),
            b"pub fn reconcile_retry_job() -> u32 {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    refund + retry\n\
}\n"
            .to_vec(),
        ));
        files.push((
            "tests/reconcile_test.rs".into(),
            b"#[test]\n\
fn reconcile_retry_job_test() {\n\
    let refund = 1;\n\
    let retry = 2;\n\
    assert_eq!(refund + retry, 3);\n\
}\n"
            .to_vec(),
        ));
    }
    if i == 0 {
        files.push((
            "assets/trunc_binary.bin".into(),
            b"\0\0ettle_refund(&self, amount: u32) -> bool {\n".to_vec(),
        ));
        let mut non_utf8 = vec![0xff, 0xfe];
        non_utf8.extend_from_slice(b" ettle_refund(&self, amount: u32) -> bool {\n");
        files.push(("src/trunc_non_utf8.txt".into(), non_utf8));
        let mut long_line = "x".repeat(3300);
        long_line.push_str(" ettle_refund(&self, amount: u32) -> bool {\n");
        files.push(("src/trunc_long_line.txt".into(), long_line.into_bytes()));
        let mut too_large = Vec::new();
        for l in 0..64000 {
            too_large.extend_from_slice(format!("large filler line {l:05}\n").as_bytes());
        }
        too_large.extend_from_slice(b"ettle_refund(&self, amount: u32) -> bool {\n");
        files.push(("src/trunc_too_large.txt".into(), too_large));
        let mut split = String::new();
        for l in 1..=90 {
            if l == 80 {
                split.push_str("SPLIT_SYNTH_BOUNDARY\n");
            } else if l == 81 {
                split.push_str("CONTINUATION_SYNTH_MARKER\n");
            } else if l == 82 {
                split.push_str("END_SYNTH_MARKER\n");
            } else {
                split.push_str(&format!("split filler line {l:03}\n"));
            }
        }
        files.push(("src/split90.txt".into(), split.into_bytes()));
        let mut big = String::new();
        for l in 0..300 {
            big.push_str(&format!(
                "pub fn grep_line_{l:03}() {{ let refund = {l}; }}\n"
            ));
        }
        files.push(("src/grep_big.rs".into(), big.into_bytes()));
    }
    files
}

fn synth_spec(urls: &[String], enabled: bool, trigrams: bool) -> ConfigSpec {
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let spec = ConfigSpec::new(&["example.com"], &refs)
        .glossary(&[("refund", &["退款"]), ("retry", &["重试"])])
        .tokens(vec![
            TokenSpec::global(),
            TokenSpec::new(SCOPED_ID, SCOPED_TOKEN, Some(&[SYNTH_SCOPE])),
        ])
        .search_extra(if trigrams {
            "trigrams = true"
        } else {
            "trigrams = false"
        })
        .extra("clone_concurrency = 32\nwarm_wait = \"120s\"\nbranch_ttl = \"3600s\"");
    if enabled {
        spec.search_repos(Some(&refs))
    } else {
        spec.search_repos(None)
    }
}

fn file_text(files: &[(String, Vec<u8>)], path: &str) -> String {
    let data = &files
        .iter()
        .find(|(p, _)| p == path)
        .unwrap_or_else(|| panic!("missing fixture file {path}"))
        .1;
    String::from_utf8(data.clone()).unwrap()
}

async fn build_synthetic_corpus(root: &Path, urls: &[String]) -> SyntheticGen {
    let mut rng = eval::Rng(SYNTH_SEED);
    let mut all_files: Vec<Vec<(String, Vec<u8>)>> = Vec::with_capacity(SYNTH_REPO_COUNT + 1);
    for i in 0..SYNTH_REPO_COUNT {
        all_files.push(synth_files(i, &mut rng));
    }
    let mut hidden_files = Vec::new();
    for i in 0..130 {
        hidden_files.push((
            format!("src/hidden_{i:03}.txt"),
            format!("const HIDDEN_{i:03}: &str = \"E_0042_00_07\";\n").into_bytes(),
        ));
    }
    all_files.push(hidden_files);
    let shas = Arc::new(std::sync::Mutex::new(vec![String::new(); urls.len()]));
    let next = AtomicUsize::new(0);
    let all_files_ref = &all_files;
    let urls_ref = urls;
    let shas_ref = &shas;
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= urls_ref.len() {
                    break;
                }
                let sha = eval::init_upstream_repo(root, &urls_ref[i], &all_files_ref[i]);
                shas_ref.lock().unwrap()[i] = sha;
            });
        }
    });
    let shas_vec = shas.lock().unwrap().clone();
    let initial_shas: BTreeMap<String, String> =
        urls.iter().cloned().zip(shas_vec.iter().cloned()).collect();
    let mut manifest_entries = Vec::new();
    let mut manifest_lines = String::new();
    for (i, url) in urls.iter().enumerate() {
        let sha = &shas_vec[i];
        manifest_lines.push_str(&format!("{url} {sha}\n"));
        manifest_entries.push(json!({
            "repo": url,
            "commit": sha,
            "files": all_files[i].len(),
            "bytes": all_files[i].iter().map(|(_, d)| d.len()).sum::<usize>(),
        }));
    }
    SyntheticGen {
        initial_shas,
        all_files,
        manifest_entries,
        manifest_lines,
    }
}

struct SyntheticGen {
    initial_shas: BTreeMap<String, String>,
    all_files: Vec<Vec<(String, Vec<u8>)>>,
    manifest_entries: Vec<Value>,
    manifest_lines: String,
}

fn build_synthetic_queries(
    initial_shas: &BTreeMap<String, String>,
    files: &[Vec<(String, Vec<u8>)>],
    synth_urls: &[String],
) -> Vec<QuerySpec> {
    let target = |i: usize, path: &str, symbol: Option<&str>, line: Option<u32>| Target {
        repo: synth_url(i),
        commit: initial_shas[&synth_url(i)].clone(),
        path: path.to_owned(),
        symbol: symbol.map(str::to_owned),
        start_line: line,
        end_line: line,
    };
    let line_for =
        |i: usize, path: &str, needle: &str| eval::line_of(&file_text(&files[i], path), needle);
    let reset_repos: Vec<usize> = (0..SYNTH_REPO_COUNT)
        .filter(|i| i % SYNTH_RESET_STRIDE == 0)
        .collect();
    let mut queries = Vec::new();
    queries.push(QuerySpec {
        id: "def_refund_failure",
        category: "definition",
        mode: Some("definition"),
        query: "refund_failure_retry".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_REFUND_REPOS
            .iter()
            .map(|&i| target(i, "src/refund_flow.rs", Some("refund_failure_retry"), None))
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "def_reconcile",
        category: "definition",
        mode: Some("definition"),
        query: "reconcile_refund_batch".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_RECONCILE_REPOS
            .iter()
            .map(|&i| target(i, "src/reconcile.rs", Some("reconcile_refund_batch"), None))
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "same_name",
        category: "same_name",
        mode: Some("definition"),
        query: "reset_state".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: reset_repos
            .iter()
            .map(|&i| target(i, "src/reset.rs", Some("reset_state"), None))
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    let mut error_targets = Vec::new();
    for i in SYNTH_ERROR_REPOS {
        let line = line_for(i, "src/errors.rs", "E_0042_00_07");
        error_targets.push(target(i, "src/errors.rs", None, Some(line)));
    }
    for i in SYNTH_LOG_REPOS {
        let line = line_for(i, "src/logs/app.log", "job_7f3a9c");
        error_targets.push(target(i, "src/logs/app.log", None, Some(line)));
    }
    queries.push(QuerySpec {
        id: "error_code",
        category: "error_code",
        mode: Some("token"),
        query: "E_0042_00_07".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: error_targets,
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "logs",
        category: "logs",
        mode: Some("token"),
        query: "job_7f3a9c".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_LOG_REPOS
            .iter()
            .map(|&i| {
                target(
                    i,
                    "src/logs/app.log",
                    None,
                    Some(line_for(i, "src/logs/app.log", "job_7f3a9c")),
                )
            })
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "full_signature",
        category: "full_signature",
        mode: Some("literal"),
        query: "pub fn settle_refund(&self, amount: u32) -> bool {".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_RECONCILE_REPOS
            .iter()
            .map(|&i| {
                target(
                    i,
                    "src/billing.rs",
                    None,
                    Some(line_for(i, "src/billing.rs", "pub fn settle_refund")),
                )
            })
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "truncated_signature",
        category: "truncated_signature",
        mode: Some("literal"),
        query: "ettle_refund(&self, amount: u32) -> bool {".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_RECONCILE_REPOS
            .iter()
            .map(|&i| {
                target(
                    i,
                    "src/billing.rs",
                    None,
                    Some(line_for(i, "src/billing.rs", "pub fn settle_refund")),
                )
            })
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "partial_identifier",
        category: "partial_identifier",
        mode: Some("literal"),
        query: "lient.ref".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_CALLER_REPOS
            .iter()
            .map(|&i| {
                target(
                    i,
                    "src/caller.rs",
                    None,
                    Some(line_for(i, "src/caller.rs", "client.refund")),
                )
            })
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "chinese",
        category: "chinese_question",
        mode: None,
        query: "退款失败如何重试".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: SYNTH_REFUND_REPOS
            .iter()
            .map(|&i| {
                target(
                    i,
                    "src/refund_flow.rs",
                    None,
                    Some(line_for(
                        i,
                        "src/refund_flow.rs",
                        "pub fn refund_failure_retry",
                    )),
                )
            })
            .collect(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "prefer_impl",
        category: "test_preference",
        mode: Some("words"),
        query: "reconcile refund retry".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: Some("implementation"),
        k: 8,
        targets: vec![target(
            SYNTH_PREF_REPOS[0],
            "src/reconcile.rs",
            None,
            Some(line_for(
                SYNTH_PREF_REPOS[0],
                "src/reconcile.rs",
                "pub fn reconcile_retry_job",
            )),
        )],
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "prefer_tests",
        category: "test_preference",
        mode: Some("words"),
        query: "reconcile refund retry".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: Some("tests"),
        k: 8,
        targets: vec![target(
            SYNTH_PREF_REPOS[0],
            "tests/reconcile_test.rs",
            None,
            Some(line_for(
                SYNTH_PREF_REPOS[0],
                "tests/reconcile_test.rs",
                "fn reconcile_retry_job_test",
            )),
        )],
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "no_results",
        category: "no_result",
        mode: None,
        query: "ZZZ_NO_SUCH_SYMBOL_7Q9".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: Vec::new(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "unsupported_short",
        category: "unsupported",
        mode: Some("literal"),
        query: "ab".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: Vec::new(),
        scan_repos: None,
        scan_only: false,
    });
    queries.push(QuerySpec {
        id: "split_probe",
        category: "split_probe",
        mode: Some("literal"),
        query: "SPLIT_SYNTH_BOUNDARY\nCONTINUATION_SYNTH_MARKER\nEND_SYNTH_MARKER".into(),
        repos: Vec::new(),
        lang: None,
        path_prefix: None,
        prefer: None,
        k: 8,
        targets: Vec::new(),
        scan_repos: Some(vec![synth_urls[0].clone()]),
        scan_only: true,
    });
    queries
}

struct Sampler {
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<(u64, u64)>,
}

fn start_sampler(cache_dir: PathBuf) -> Sampler {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = tokio::spawn(async move {
        let mut max_disk = 0u64;
        let mut max_rss = 0u64;
        loop {
            max_disk = max_disk.max(gitfard::search::index_usage(&cache_dir).total);
            max_rss = max_rss.max(eval::resident_bytes());
            if stop2.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (max_disk, max_rss)
    });
    Sampler { stop, handle }
}

impl Sampler {
    async fn stop(self) -> (u64, u64) {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.await.unwrap()
    }
}

#[derive(Default, Clone, serde::Serialize)]
struct LoadStats {
    requests: usize,
    errors: usize,
    wall_secs: f64,
    latencies_ms: Vec<f64>,
    error_codes: BTreeMap<String, usize>,
}

impl LoadStats {
    fn p95_ms(&self) -> f64 {
        percentile(&self.latencies_ms, 0.95)
    }

    fn rps(&self) -> f64 {
        if self.wall_secs <= 0.0 {
            0.0
        } else {
            self.requests as f64 / self.wall_secs
        }
    }

    fn merge(&mut self, other: LoadStats) {
        self.requests += other.requests;
        self.errors += other.errors;
        self.latencies_ms.extend(other.latencies_ms);
        for (k, v) in other.error_codes {
            *self.error_codes.entry(k).or_default() += v;
        }
    }
}

async fn fixed_load(
    api: std::net::SocketAddr,
    token: &str,
    bodies: Arc<Vec<Value>>,
    workers: usize,
    total: usize,
) -> LoadStats {
    let next = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let bodies = bodies.clone();
        let next = next.clone();
        let token = token.to_owned();
        set.spawn(async move {
            let mut stats = LoadStats::default();
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= total {
                    break;
                }
                let body = &bodies[i % bodies.len()];
                let t = Instant::now();
                let (status, r) =
                    eval::http_json(api, "POST", "/v2/search_code", Some(&token), Some(body)).await;
                stats.latencies_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                stats.requests += 1;
                if status != 200 {
                    stats.errors += 1;
                    let code = r["error"]["code"].as_str().unwrap_or("unknown").to_owned();
                    *stats.error_codes.entry(code).or_default() += 1;
                }
            }
            stats
        });
    }
    let mut all = LoadStats::default();
    while let Some(res) = set.join_next().await {
        all.merge(res.unwrap());
    }
    all.wall_secs = started.elapsed().as_secs_f64();
    all
}

async fn start_open_load(
    api: std::net::SocketAddr,
    token: &str,
    bodies: Arc<Vec<Value>>,
    workers: usize,
    stop: Arc<AtomicBool>,
) -> Vec<tokio::task::JoinHandle<LoadStats>> {
    let mut handles = Vec::new();
    for w in 0..workers {
        let bodies = bodies.clone();
        let stop = stop.clone();
        let token = token.to_owned();
        handles.push(tokio::spawn(async move {
            let mut stats = LoadStats::default();
            let mut i = w;
            while !stop.load(Ordering::Relaxed) {
                let body = &bodies[i % bodies.len()];
                let t = Instant::now();
                let (status, r) =
                    eval::http_json(api, "POST", "/v2/search_code", Some(&token), Some(body)).await;
                stats.latencies_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                stats.requests += 1;
                if status != 200 {
                    stats.errors += 1;
                    let code = r["error"]["code"].as_str().unwrap_or("unknown").to_owned();
                    *stats.error_codes.entry(code).or_default() += 1;
                }
                i += workers;
            }
            stats
        }));
    }
    handles
}

#[derive(Clone, Debug, serde::Serialize)]
struct IncrementalResult {
    label: String,
    updates: usize,
    verified_updates: usize,
    update_phase_secs: f64,
    update_throughput_per_sec: f64,
    publish_lag_p95_ms: f64,
    publish_lag_mean_ms: f64,
    load_requests: usize,
    load_errors: usize,
    load_p95_ms: f64,
    load_rps: f64,
    load_wall_secs: f64,
    rss_peak_bytes: u64,
    disk_peak_bytes: u64,
    index_active_after: u64,
}

async fn run_incremental_phase(
    api: std::net::SocketAddr,
    token: &str,
    cache: &Arc<gitfard::cache::RepoCache>,
    root: &Path,
    label: &str,
    load_bodies: Arc<Vec<Value>>,
    cache_dir: &Path,
) -> IncrementalResult {
    let stop = Arc::new(AtomicBool::new(false));
    let load_started = Instant::now();
    let handles = start_open_load(api, token, load_bodies, 8, stop.clone()).await;
    let sampler = start_sampler(cache_dir.to_path_buf());
    let phase_start = Instant::now();
    let mut lags = Vec::new();
    let mut verified = 0usize;
    for (j, &i) in SYNTH_INCREMENTAL_REPOS.iter().enumerate() {
        let url = synth_url(i);
        let word = format!("INC_{label}_{j:02}_WORD");
        let content =
            format!("pub fn incremental_{label}_{j:02}() -> &'static str {{\n    \"{word}\"\n}}\n");
        let sha = eval::commit_and_push(
            root,
            &url,
            &[("src/incremental.rs".into(), Some(content.into_bytes()))],
            &format!("incremental {label} {j:02}"),
        );
        eval::sync_cached_bare(cache_dir, &url, root, &sha);
        let committed = Instant::now();
        cache.schedule_search_repo(&url);
        let poll_body = json!({
            "query": word,
            "mode": "token",
            "repos": [url],
            "k": 1,
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (status, r) = eval::http_json(
                api,
                "POST",
                "/v2/search_code",
                Some(token),
                Some(&poll_body),
            )
            .await;
            if status == 200 {
                let hits = r["hits"].as_array().cloned().unwrap_or_default();
                if let Some(hit) = hits.first() {
                    assert_eq!(hit["repo"], json!(url), "{r}");
                    assert_eq!(hit["path"], "src/incremental.rs", "{r}");
                    assert_eq!(hit["resolved_commit"], json!(sha), "{r}");
                    verified += 1;
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "incremental publish timed out for {url}: {status} {r}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        lags.push(committed.elapsed().as_secs_f64() * 1000.0);
    }
    let update_phase_secs = phase_start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let mut load = LoadStats::default();
    for handle in handles {
        load.merge(handle.await.unwrap());
    }
    let load_wall_secs = load_started.elapsed().as_secs_f64();
    load.wall_secs = load_wall_secs;
    let (disk_peak_bytes, rss_peak_bytes) = sampler.stop().await;
    let after_usage = gitfard::search::index_usage(cache_dir);
    let lag_mean = lags.iter().sum::<f64>() / lags.len().max(1) as f64;
    IncrementalResult {
        label: label.to_owned(),
        updates: SYNTH_INCREMENTAL_REPOS.len(),
        verified_updates: verified,
        update_phase_secs,
        update_throughput_per_sec: SYNTH_INCREMENTAL_REPOS.len() as f64 / update_phase_secs,
        publish_lag_p95_ms: percentile(&lags, 0.95),
        publish_lag_mean_ms: lag_mean,
        load_requests: load.requests,
        load_errors: load.errors,
        load_p95_ms: load.p95_ms(),
        load_rps: load.rps(),
        load_wall_secs,
        rss_peak_bytes,
        disk_peak_bytes,
        index_active_after: after_usage.active,
    }
}

/// Parallel direct Git scan prefetch for every authorized repo and literal query with targets.
fn prefetch_raw_scans(
    raw_cache: &mut RawScanCache,
    queries: &[QuerySpec],
    cached_dir: &Path,
    expected_shas: &BTreeMap<String, String>,
    allowed: &BTreeSet<String>,
) {
    let mut tasks: Vec<(String, String, String)> = Vec::new();
    for q in queries {
        if q.requested_mode() != "literal"
            || q.scan_repos.is_some()
            || !(q.scan_only || !q.targets.is_empty())
        {
            continue;
        }
        for repo in allowed {
            if let Some(sha) = expected_shas.get(repo) {
                tasks.push((repo.clone(), sha.clone(), q.query.clone()));
            }
        }
    }
    let threads = 8usize;
    let chunk = tasks.len().div_ceil(threads).max(1);
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for part in tasks.chunks(chunk) {
            handles.push(scope.spawn(|| {
                part.iter()
                    .map(|(repo, sha, query)| {
                        let bare = eval::cached_bare(cached_dir, repo);
                        let matches = eval::raw_exact_scan(&bare, sha, query);
                        ((repo.clone(), sha.clone(), query.clone()), matches)
                    })
                    .collect::<Vec<_>>()
            }));
        }
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for (key, matches) in results {
        raw_cache.scans.insert(key, matches);
    }
}

fn load_bodies(queries: &[QuerySpec], ids: &[&str]) -> Vec<Value> {
    ids.iter()
        .map(|id| query_by_id(queries, id).request_value())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "evaluation harness: run in release with --ignored --nocapture --test-threads=1"]
async fn synthetic_thousand_repo_evaluation() {
    let out_dir = eval::write_eval_output("thousand_start", &json!({"status": "running"}));
    println!(
        "env harness=thousand scenario=synthetic_thousand seed={SYNTH_SEED} \
         synthetic_repos={SYNTH_REPO_COUNT} extra_distractor=1 command=\"cargo test --release --locked -p gitfard --features search-eval --test search_eval -- --ignored --nocapture --test-threads=1\""
    );
    println!("env {}", eval::hardware_summary());
    println!("env out_dir={}", out_dir.display());

    let mut synth_urls: Vec<String> = (0..SYNTH_REPO_COUNT).map(synth_url).collect();
    let mut urls = synth_urls.clone();
    urls.push(HIDDEN.to_owned());
    synth_urls.truncate(SYNTH_REPO_COUNT);
    let spec_disabled = synth_spec(&urls, false, false);
    let no_repos: support::Repos<'_> = &[];
    let mut fx = Fixture::new(no_repos, spec_disabled);
    let root = fx.tmp.path().to_path_buf();
    let gen = build_synthetic_corpus(&root, &urls).await;
    let initial_shas = gen.initial_shas.clone();
    let queries = build_synthetic_queries(&initial_shas, &gen.all_files, &synth_urls);
    for i in 0..SYNTH_REPO_COUNT {
        assert_eq!(
            initial_shas[&synth_urls[i]],
            initial_shas[&synth_urls[i]].to_lowercase()
        );
    }
    let manifest_hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(gen.manifest_lines.as_bytes());
        hex::encode(hasher.finalize())
    };
    println!(
        "manifest seed={SYNTH_SEED} repos={} hidden_distractor=true entries={} manifest_sha256={} \
         manifest_lines={}",
        urls.len(),
        gen.manifest_entries.len(),
        manifest_hash,
        gen.manifest_lines.lines().count()
    );
    let files_total: usize = gen.all_files.iter().map(Vec::len).sum();
    let bytes_total: usize = gen
        .all_files
        .iter()
        .flat_map(|f| f.iter())
        .map(|(_, d)| d.len())
        .sum();
    println!(
        "manifest_summary synthetic_repos={SYNTH_REPO_COUNT} fixture_files={files_total} \
         fixture_bytes={bytes_total} first_repo={} last_repo={}",
        synth_urls[0],
        synth_urls[SYNTH_REPO_COUNT - 1]
    );

    let server = eval::start_server(fx.config.clone(), fx.cache.clone()).await;
    let scoped_ctx = TokenCtx {
        token_id: SCOPED_ID.into(),
        scope: Some(vec![SYNTH_SCOPE.into()]),
    };

    // Clone all upstreams while search is disabled.
    let warm_start = Instant::now();
    let next = Arc::new(AtomicUsize::new(0));
    let urls_arc = Arc::new(urls.clone());
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let urls = urls_arc.clone();
        let next = next.clone();
        let api = server.api;
        set.spawn(async move {
            let mut done = 0usize;
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= urls.len() {
                    break;
                }
                let (status, r) = eval::http_json(
                    api,
                    "POST",
                    "/v1/list",
                    Some(GOOD_TOKEN),
                    Some(&json!({"repo": urls[i]})),
                )
                .await;
                assert_eq!(status, 200, "warm {}: {r}", urls[i]);
                done += 1;
            }
            done
        });
    }
    let mut warmed = 0usize;
    while let Some(res) = set.join_next().await {
        warmed += res.unwrap();
    }
    assert_eq!(warmed, urls.len());
    let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    let mut cloned_synth = 0usize;
    for url in &synth_urls {
        if eval::cached_bare(&fx.cache_dir, url).exists() {
            cloned_synth += 1;
        }
    }
    println!(
        "warm warmed_repos={warmed} synthetic_cloned={cloned_synth}/{SYNTH_REPO_COUNT} \
         duration_ms={warm_ms:.3}"
    );

    // Single-repo grep baseline before enabling search (repo-0000 has 302 matching lines).
    let grep_pattern = "refund";
    let grep_before =
        grep_pages_http(server.api, GOOD_TOKEN, &synth_urls[0], grep_pattern, 50).await;
    assert!(
        grep_before.pages.len() >= 2,
        "grep continuation must be exercised: {} pages",
        grep_before.pages.len()
    );
    let (grep_p95_before, grep_rps_before) =
        measure_grep_latency_repo(server.api, GOOD_TOKEN, &synth_urls[0], "refund", 20).await;
    println!(
        "grep phase=before_search repo={} matches={} pages={} p95_ms={:.3} rps={:.1}",
        synth_urls[0],
        grep_before.matches(),
        grep_before.pages.len(),
        grep_p95_before,
        grep_rps_before
    );

    let allowed_synth: BTreeSet<String> = synth_urls.iter().cloned().collect();
    let mut raw_cache = RawScanCache::default();

    // ---- Off build (trigrams=false) ----
    let spec_off = synth_spec(&urls, true, false);
    let sampler = start_sampler(fx.cache_dir.clone());
    let t0 = Instant::now();
    fx.reload(spec_off);
    fx.cache.search_index().wait_idle().await;
    let build_off_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (build_off_disk_peak, build_off_rss_peak) = sampler.stop().await;
    let (st, off_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(st, 200);
    assert_eq!(off_status["search"]["state"], "ready", "{off_status}");
    let off_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    let off_generation = off_summary.generation.clone().unwrap();
    println!(
        "build build=off phase=first_build duration_ms={:.3} repos_per_sec={:.1} \
         state={} configured_repos={} indexed_repos={} ready_repos={} lagging_repos={} \
         not_ready_repos={} files={} segments={} bytes={} skipped={:?} \
         syntax_fallback_files={} active_bytes={} building_bytes={} rollback_bytes={} \
         total_index_bytes={} peak_index_bytes={} peak_rss_bytes={} \
         admin_publish_lag={} rollback_available={}",
        build_off_ms,
        off_summary.configured_repos as f64 / (build_off_ms / 1000.0).max(0.001),
        off_summary.state,
        off_summary.configured_repos,
        off_summary.indexed_repos,
        off_summary.ready_repos,
        off_summary.lagging_repos,
        off_summary.not_ready_repos,
        off_summary.files,
        off_summary.segments,
        off_summary.bytes,
        off_summary.skipped,
        off_summary.syntax_fallback_files,
        off_summary.index_bytes.active,
        off_summary.index_bytes.building,
        off_summary.index_bytes.rollback,
        off_summary.index_bytes.total,
        build_off_disk_peak,
        build_off_rss_peak,
        off_status["search"]["publish_lag_seconds"],
        off_summary.rollback_available,
    );
    let (_, metrics_text) = eval::admin_text(server.admin, "/metrics").await;
    assert!(metrics_text.contains("gitfar_search_state{state=\"ready\"} 1"));

    // Hidden distractor is indexed and high-scoring for a global caller.
    let error_body = query_by_id(&queries, "error_code").request_value();
    let (st, global_error) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(GOOD_TOKEN),
        Some(&error_body),
    )
    .await;
    assert_eq!(st, 200, "{global_error}");
    let hidden_hits = global_error["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["repo"] == HIDDEN)
        .count();
    assert!(
        hidden_hits > 0,
        "hidden distractor should be indexed and rank for global caller: {global_error}"
    );

    let outcomes_off = measure_quality(
        server.api,
        SCOPED_TOKEN,
        &scoped_ctx,
        &fx.config,
        &fx.cache,
        &queries,
    )
    .await;
    let metrics_off = summarize(&outcomes_off, &queries);
    print_metrics("build=off scope=scoped", &metrics_off);
    let breakdowns_off = print_breakdowns("off", &outcomes_off, &queries);
    let chinese_off = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "chinese")
        .unwrap();
    assert_eq!(chinese_off.route.as_deref(), Some("words"));
    assert!(
        chinese_off
            .warnings
            .iter()
            .any(|w| w == "glossary_concepts_only"),
        "Chinese question must record glossary fallback: {:?}",
        chinese_off.warnings
    );
    prefetch_raw_scans(
        &mut raw_cache,
        &queries,
        &fx.cache_dir,
        &initial_shas,
        &allowed_synth,
    );
    let verify_off = verify_outcomes(
        &outcomes_off,
        &queries,
        server.api,
        SCOPED_TOKEN,
        &fx.cache_dir,
        &initial_shas,
        &allowed_synth,
        false,
        &mut raw_cache,
    )
    .await;
    println!("verify build=off {:?}", verify_off);
    assert_eq!(verify_off.authz_violations, 0);
    assert_eq!(verify_off.verbatim_false_positives, 0);
    assert_eq!(verify_off.wrong_sha, 0);
    assert_eq!(verify_off.coordinate_mismatches, 0);
    assert_eq!(verify_off.protocol_violations, 0);

    // Steady-state read off: fixed concurrent load + resource sampling.
    let load_bodies_vec = Arc::new(load_bodies(
        &queries,
        &["error_code", "def_refund_failure", "logs", "same_name"],
    ));
    let sampler = start_sampler(fx.cache_dir.clone());
    let load_off = fixed_load(server.api, SCOPED_TOKEN, load_bodies_vec.clone(), 8, 400).await;
    let (steady_off_disk_peak, steady_off_rss_peak) = sampler.stop().await;
    assert_eq!(
        load_off.errors, 0,
        "steady load off: {:?}",
        load_off.error_codes
    );
    println!(
        "steady build=off requests={} errors={} concurrency=8 p95_ms={:.3} rps={:.1} \
         peak_index_bytes={} peak_rss_bytes={} active_bytes={} publish_lag_seconds=0.0",
        load_off.requests,
        load_off.errors,
        load_off.p95_ms(),
        load_off.rps(),
        steady_off_disk_peak,
        steady_off_rss_peak,
        off_summary.index_bytes.active,
    );

    // Concurrent incremental publication off.
    let incremental_off = run_incremental_phase(
        server.api,
        SCOPED_TOKEN,
        &fx.cache,
        &root,
        "OFF",
        load_bodies_vec.clone(),
        &fx.cache_dir,
    )
    .await;
    assert_eq!(
        incremental_off.verified_updates,
        SYNTH_INCREMENTAL_REPOS.len()
    );
    assert_eq!(incremental_off.load_errors, 0);
    println!(
        "incremental build=off {}",
        serde_json::to_string(&incremental_off).unwrap()
    );
    // Restore the initial commits before rebuilding with trigrams on the same commits.
    for &i in &SYNTH_INCREMENTAL_REPOS {
        let url = synth_url(i);
        eval::reset_repo_to(&root, &fx.cache_dir, &url, &initial_shas[&url]);
    }
    fx.cache.schedule_search_reconcile();
    fx.cache.search_index().wait_idle().await;
    let first_word = "INC_OFF_00_WORD";
    let (st, reset_check) = eval::http_json(
        server.api,
        "POST",
        "/v2/search_code",
        Some(SCOPED_TOKEN),
        Some(&json!({"query": first_word, "mode": "token", "repos": [synth_url(SYNTH_INCREMENTAL_REPOS[0])]})),
    )
    .await;
    assert_eq!(st, 200, "{reset_check}");
    assert_eq!(
        reset_check["hits"],
        json!([]),
        "incremental token should be gone after reset: {reset_check}"
    );

    // ---- On build (trigrams=true) ----
    let spec_on = synth_spec(&urls, true, true);
    let sampler = start_sampler(fx.cache_dir.clone());
    let t0 = Instant::now();
    fx.reload(spec_on);
    fx.cache.search_index().wait_idle().await;
    let build_on_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (build_on_disk_peak, build_on_rss_peak) = sampler.stop().await;
    let (st, on_status) = eval::admin_json(server.admin, "/status").await;
    assert_eq!(st, 200);
    assert_eq!(on_status["search"]["state"], "ready", "{on_status}");
    let on_summary = fx.cache.search_index().eval_summary(&fx.cache).unwrap();
    assert!(on_summary.has_trigrams);
    assert_ne!(
        on_summary.generation.as_deref(),
        Some(off_generation.as_str())
    );
    assert!(on_summary.rollback_available);
    assert!(on_summary.index_bytes.active > off_summary.index_bytes.active);
    println!(
        "build build=on phase=first_build duration_ms={:.3} repos_per_sec={:.1} \
         state={} configured_repos={} indexed_repos={} ready_repos={} lagging_repos={} \
         not_ready_repos={} files={} segments={} bytes={} skipped={:?} \
         syntax_fallback_files={} active_bytes={} building_bytes={} rollback_bytes={} \
         total_index_bytes={} peak_index_bytes={} peak_rss_bytes={} \
         admin_publish_lag={} rollback_available={} previous_generation={}",
        build_on_ms,
        on_summary.configured_repos as f64 / (build_on_ms / 1000.0).max(0.001),
        on_summary.state,
        on_summary.configured_repos,
        on_summary.indexed_repos,
        on_summary.ready_repos,
        on_summary.lagging_repos,
        on_summary.not_ready_repos,
        on_summary.files,
        on_summary.segments,
        on_summary.bytes,
        on_summary.skipped,
        on_summary.syntax_fallback_files,
        on_summary.index_bytes.active,
        on_summary.index_bytes.building,
        on_summary.index_bytes.rollback,
        on_summary.index_bytes.total,
        build_on_disk_peak,
        build_on_rss_peak,
        on_status["search"]["publish_lag_seconds"],
        on_summary.rollback_available,
        off_generation,
    );

    let outcomes_on = measure_quality(
        server.api,
        SCOPED_TOKEN,
        &scoped_ctx,
        &fx.config,
        &fx.cache,
        &queries,
    )
    .await;
    let metrics_on = summarize(&outcomes_on, &queries);
    print_metrics("build=on scope=scoped", &metrics_on);
    let breakdowns_on = print_breakdowns("on", &outcomes_on, &queries);
    let chinese_on = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "chinese")
        .unwrap();
    assert_eq!(chinese_on.route.as_deref(), Some("words"));
    assert!(
        chinese_on
            .warnings
            .iter()
            .any(|w| w == "glossary_concepts_only"),
        "Chinese question must record glossary fallback: {:?}",
        chinese_on.warnings
    );
    raw_cache.readbacks.clear();
    let verify_on = verify_outcomes(
        &outcomes_on,
        &queries,
        server.api,
        SCOPED_TOKEN,
        &fx.cache_dir,
        &initial_shas,
        &allowed_synth,
        false,
        &mut raw_cache,
    )
    .await;
    println!("verify build=on {:?}", verify_on);
    assert_eq!(verify_on.authz_violations, 0);
    assert_eq!(verify_on.verbatim_false_positives, 0);
    assert_eq!(verify_on.wrong_sha, 0);
    assert_eq!(verify_on.coordinate_mismatches, 0);
    assert_eq!(verify_on.protocol_violations, 0);

    let sampler = start_sampler(fx.cache_dir.clone());
    let load_on = fixed_load(server.api, SCOPED_TOKEN, load_bodies_vec.clone(), 8, 400).await;
    let (steady_on_disk_peak, steady_on_rss_peak) = sampler.stop().await;
    assert_eq!(
        load_on.errors, 0,
        "steady load on: {:?}",
        load_on.error_codes
    );
    println!(
        "steady build=on requests={} errors={} concurrency=8 p95_ms={:.3} rps={:.1} \
         peak_index_bytes={} peak_rss_bytes={} active_bytes={} publish_lag_seconds=0.0",
        load_on.requests,
        load_on.errors,
        load_on.p95_ms(),
        load_on.rps(),
        steady_on_disk_peak,
        steady_on_rss_peak,
        on_summary.index_bytes.active,
    );

    let incremental_on = run_incremental_phase(
        server.api,
        SCOPED_TOKEN,
        &fx.cache,
        &root,
        "ON",
        load_bodies_vec.clone(),
        &fx.cache_dir,
    )
    .await;
    assert_eq!(
        incremental_on.verified_updates,
        SYNTH_INCREMENTAL_REPOS.len()
    );
    assert_eq!(incremental_on.load_errors, 0);
    println!(
        "incremental build=on {}",
        serde_json::to_string(&incremental_on).unwrap()
    );

    // Grep after search/trigram enable on the same commit of repo-0000.
    let grep_after =
        grep_pages_http(server.api, GOOD_TOKEN, &synth_urls[0], grep_pattern, 50).await;
    assert_eq!(
        grep_before.pages, grep_after.pages,
        "grep pages changed after enabling search"
    );
    assert_eq!(grep_before.resolved_commit, grep_after.resolved_commit);
    let (grep_p95_after, grep_rps_after) =
        measure_grep_latency_repo(server.api, GOOD_TOKEN, &synth_urls[0], "refund", 20).await;
    println!(
        "grep phase=after_search_trigrams matches={} pages={} identical=true p95_ms={:.3} rps={:.1}",
        grep_after.matches(),
        grep_after.pages.len(),
        grep_p95_after,
        grep_rps_after
    );

    let unsupported_off = outcomes_off.iter().filter(|o| is_unsupported(o)).count();
    let unsupported_on = outcomes_on.iter().filter(|o| is_unsupported(o)).count();
    let trunc_hits_off = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "truncated_signature")
        .unwrap()
        .hits
        .len();
    let trunc_hits_on = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "truncated_signature")
        .unwrap()
        .hits
        .len();
    let partial_off_unsupported = outcomes_off
        .iter()
        .find(|o| queries[o.spec].id == "partial_identifier")
        .map(is_unsupported)
        .unwrap_or(false);
    let partial_on_hits = outcomes_on
        .iter()
        .find(|o| queries[o.spec].id == "partial_identifier")
        .unwrap()
        .hits
        .len();
    assert_eq!(
        trunc_hits_off, 0,
        "off build must miss truncated signature targets"
    );
    assert!(
        trunc_hits_on > trunc_hits_off,
        "trigram build must recover truncated signature targets"
    );
    assert!(partial_off_unsupported);
    assert!(partial_on_hits > 0);
    assert!(metrics_off.literal_truncations > 0);
    assert_eq!(metrics_on.literal_truncations, 0);
    println!(
        "compare scenario=thousand unsupported_off={} unsupported_on={} \
         truncated_hits_off={} truncated_hits_on={} partial_off_unsupported={} partial_on_hits={} \
         index_active_off={} index_active_on={} index_growth_bytes={} index_growth_pct={:.2} \
         steady_p95_ms_off={:.3} steady_p95_ms_on={:.3} steady_rps_off={:.1} steady_rps_on={:.1} \
         grep_p95_ms_before={:.3} grep_p95_ms_after={:.3}",
        unsupported_off,
        unsupported_on,
        trunc_hits_off,
        trunc_hits_on,
        partial_off_unsupported,
        partial_on_hits,
        off_summary.index_bytes.active,
        on_summary.index_bytes.active,
        on_summary
            .index_bytes
            .active
            .saturating_sub(off_summary.index_bytes.active),
        (on_summary.index_bytes.active as f64 / off_summary.index_bytes.active.max(1) as f64 - 1.0)
            * 100.0,
        load_off.p95_ms(),
        load_on.p95_ms(),
        load_off.rps(),
        load_on.rps(),
        grep_p95_before,
        grep_p95_after,
    );

    println!(
        "real_sample status=not_run reason=no_real_labeled_corpus_supplied \
         table=separate_from_synthetic format=research/tantivy-search-evaluation.md#真实样本输入格式"
    );
    let compact_manifest: Vec<Value> = gen.manifest_entries.clone();
    let failures = verify_off.authz_violations
        + verify_off.verbatim_false_positives
        + verify_off.wrong_sha
        + verify_off.coordinate_mismatches
        + verify_off.protocol_violations
        + verify_on.authz_violations
        + verify_on.verbatim_false_positives
        + verify_on.wrong_sha
        + verify_on.coordinate_mismatches
        + verify_on.protocol_violations
        + incremental_off.load_errors
        + incremental_on.load_errors
        + load_off.errors
        + load_on.errors;
    println!(
        "verdict scenario=thousand result={} failures={} authz_violations=0 \
         verbatim_false_positives=0 wrong_sha=0 coordinate_mismatches=0 protocol_regression=0 \
         grep_regression=0 incomplete={}",
        if failures == 0 { "PASS" } else { "FAIL" },
        failures,
        off_summary.not_ready_repos > 0 || on_summary.not_ready_repos > 0
    );
    assert_eq!(failures, 0);

    let summary = json!({
        "scenario": "synthetic_thousand",
        "seed": SYNTH_SEED,
        "manifest": {
            "sha256": manifest_hash,
            "repos": urls.len(),
            "synthetic_repos": SYNTH_REPO_COUNT,
            "hidden_distractor": true,
            "entries": compact_manifest,
        },
        "env": eval::hardware_summary(),
        "config": {
            "glossary": {"refund": ["退款"], "retry": ["重试"]},
            "scope": SYNTH_SCOPE,
            "index_threads": 1,
            "writer_memory": "50MB",
            "k": 8,
            "rounds": 3,
            "warmup": "interleaved forward/reverse",
        },
        "warm": {"warmed_repos": warmed, "synthetic_cloned": cloned_synth, "duration_ms": warm_ms},
        "build": {
            "off": {
                "duration_ms": build_off_ms,
                "peak_index_bytes": build_off_disk_peak,
                "peak_rss_bytes": build_off_rss_peak,
                "summary": off_summary,
                "metrics": metrics_off,
                "breakdowns": breakdowns_off,
            },
            "on": {
                "duration_ms": build_on_ms,
                "peak_index_bytes": build_on_disk_peak,
                "peak_rss_bytes": build_on_rss_peak,
                "summary": on_summary,
                "metrics": metrics_on,
                "breakdowns": breakdowns_on,
            },
        },
        "verify": {"off": verify_off, "on": verify_on},
        "steady": {
            "off": {"requests": load_off.requests, "errors": load_off.errors, "concurrency": 8,
                    "p95_ms": load_off.p95_ms(), "rps": load_off.rps(),
                    "peak_index_bytes": steady_off_disk_peak, "peak_rss_bytes": steady_off_rss_peak},
            "on": {"requests": load_on.requests, "errors": load_on.errors, "concurrency": 8,
                   "p95_ms": load_on.p95_ms(), "rps": load_on.rps(),
                   "peak_index_bytes": steady_on_disk_peak, "peak_rss_bytes": steady_on_rss_peak},
        },
        "incremental": {"off": incremental_off, "on": incremental_on},
        "grep": {
            "before": {"matches": grep_before.matches(), "pages": grep_before.pages.len(),
                       "p95_ms": grep_p95_before, "rps": grep_rps_before},
            "after": {"matches": grep_after.matches(), "pages": grep_after.pages.len(),
                      "p95_ms": grep_p95_after, "rps": grep_rps_after, "identical": true},
        },
        "real_sample": {"status": "not_run", "reason": "no_real_labeled_corpus_supplied",
                        "format": "research/tantivy-search-evaluation.md#真实样本输入格式"},
        "verdict": {"result": if failures == 0 { "PASS" } else { "FAIL" }, "failures": failures,
                    "incomplete": off_summary.not_ready_repos > 0 || on_summary.not_ready_repos > 0},
    });
    let dir = eval::write_eval_output("thousand", &summary);
    println!("out_dir={} file=thousand.json", dir.display());
    server.stop().await;
}

async fn measure_grep_latency_repo(
    server: std::net::SocketAddr,
    token: &str,
    repo: &str,
    pattern: &str,
    rounds: usize,
) -> (f64, f64) {
    let body = json!({
        "repo": repo,
        "pattern": pattern,
        "fixed_string": true,
        "max_results": 1000,
    });
    let mut lat = Vec::with_capacity(rounds);
    let started = Instant::now();
    for _ in 0..rounds {
        let t = Instant::now();
        let (status, r) =
            eval::http_json(server, "POST", "/v1/grep", Some(token), Some(&body)).await;
        assert_eq!(status, 200, "{r}");
        lat.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let wall = started.elapsed().as_secs_f64();
    (percentile(&lat, 0.95), rounds as f64 / wall)
}
