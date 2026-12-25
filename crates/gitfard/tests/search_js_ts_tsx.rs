//! Definition search over HTTP `search_code` and `read` for JavaScript, TypeScript and TSX:
//! bindings, class methods, generic declarations, overload implementations and JSX components.

mod support;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const ALPHA: &str = "example.com/acme/alpha";

fn read_text_lines(read: &Value) -> Vec<String> {
    read["text"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(|l| l.split_once('\t').unwrap().1.to_owned())
        .collect()
}

fn read_back(fx: &Fixture, hit: &Value) -> (usize, usize, Vec<String>) {
    let repo = hit["repo"].as_str().unwrap();
    let sha = hit["resolved_commit"].as_str().unwrap();
    let path = hit["path"].as_str().unwrap();
    let start = hit["start_line"].as_u64().unwrap() as usize;
    let end = hit["end_line"].as_u64().unwrap() as usize;
    let expected: Vec<String> = fx.upstream_lines(repo, sha, path)[start - 1..end].to_vec();
    let snippet: Vec<String> = hit["snippet"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .map(str::to_owned)
        .collect();
    assert_eq!(
        snippet, expected,
        "snippet must be continuous source lines: {hit}"
    );
    (start, end, expected)
}

async fn assert_reads_back(fx: &Fixture, hit: &Value) {
    let (start, end, expected) = read_back(fx, hit);
    let (status, read) = fx
        .read(
            GOOD_TOKEN,
            hit["repo"].as_str().unwrap(),
            hit["resolved_commit"].as_str().unwrap(),
            hit["path"].as_str().unwrap(),
            Some(start as u32),
            Some(end as u32),
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{read}");
    assert_eq!(read["resolved_commit"], hit["resolved_commit"]);
    assert_eq!(read_text_lines(&read), expected, "{hit}");
}

const JS_BILLING: &str = r#"// JS_HEAD_MARKER
import { phantom_import } from "./phantom";

// Refunds an amount.
function computeRefund(amount) {
  return amount;
}

class Billing {
  // Processes a refund.
  refund(amount) {
    return phantom_import(amount);
  }

  caller() {
    return this.refund(1);
  }
}

// Formats a refund.
const formatRefund = (amount) => {
  return `refund ${amount}`;
};

const totals = [1, 2].map((value) => value * 2);

const called = computeRefund(1);
// JS_TAIL_MARKER
"#;

fn js_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(ALPHA, &[("src/billing.js", JS_BILLING.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn js_arrow_uses_binding_name() {
    let fx = js_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "formatRefund", "mode": "definition"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["route"], "definition", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{r}");
    let hit = &hits[0];
    assert_eq!(hit["repo"], ALPHA, "{hit}");
    assert_eq!(hit["resolved_commit"], sha, "{hit}");
    assert_eq!(hit["path"], "src/billing.js", "{hit}");
    assert_eq!(hit["lang"], "javascript", "{hit}");
    assert_eq!(hit["symbol"], "formatRefund", "{hit}");
    assert_eq!(
        (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
        (Some(20), Some(23)),
        "leading comment and arrow body are part of the definition: {hit}"
    );
    assert_reads_back(&fx, hit).await;

    for (name, start, end) in [
        ("computeRefund", 4u64, 7u64),
        ("refund", 10, 13),
        ("caller", 15, 17),
    ] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": name, "mode": "definition"}))
            .await;
        let dhits = d["hits"].as_array().unwrap();
        assert_eq!(dhits.len(), 1, "{name}: {d}");
        let dh = &dhits[0];
        assert_eq!(dh["lang"], "javascript", "{name}: {dh}");
        assert_eq!(dh["symbol"], name, "{name}: {dh}");
        assert_eq!(
            (dh["start_line"].as_u64(), dh["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{name}: {dh}"
        );
        assert_reads_back(&fx, dh).await;
    }

    let qualified = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Billing.refund", "mode": "definition"}),
        )
        .await;
    let qhits = qualified["hits"].as_array().unwrap();
    assert_eq!(qhits.len(), 1, "{qualified}");
    assert_eq!(qhits[0]["start_line"], 10, "{qualified}");
    assert_eq!(qhits[0]["end_line"], 13, "{qualified}");

    // Calls, imports, anonymous callbacks and ordinary constants are not definitions.
    for query in [
        "phantom_import",
        "Other.refund",
        "totals",
        "called",
        "value",
    ] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{query}: {d}");
    }
    let token = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "phantom_import", "mode": "token"}),
        )
        .await;
    assert!(
        token["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["snippet"]
                .as_str()
                .unwrap()
                .contains("import { phantom_import }")),
        "import stays lexically searchable: {token}"
    );
}

const TS_STORE: &str = r#"// TS_HEAD_MARKER
type RefundFn = (amount: number) => number;

interface Refunder {
  refund(amount: number): number;
}

function identity<T>(value: T): T;
function identity<T>(value: T): T {
  return value;
}

class Store<T> {
  refund(amount: number): number;
  refund(amount: number): number {
    return amount;
  }

  getItem<T>(key: string): T | null {
    return null;
  }

  // Reads an item.
  readItem<T>(key: string): T | null {
    return this.getItem<T>(key);
  }
}

const arrowIdentity = <T,>(value: T): T => value;
// TS_TAIL_MARKER
"#;

fn ts_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(ALPHA, &[("src/store.ts", TS_STORE.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn typescript_signature_is_not_an_implementation() {
    let fx = ts_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    for (query, symbol, start, end) in [
        ("identity", "identity", 9u64, 11u64),
        ("refund", "refund", 15, 17),
        ("Store.refund", "refund", 15, 17),
        ("getItem", "getItem", 19, 21),
        ("Store.readItem", "readItem", 23, 26),
        ("arrowIdentity", "arrowIdentity", 29, 29),
    ] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(r["diagnostics"]["route"], "definition", "{query}: {r}");
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{query}: {r}");
        assert_eq!(r["diagnostics"]["warnings"], json!([]), "{query}: {r}");
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(
            hits.len(),
            1,
            "{query}: only implementation, not signatures: {r}"
        );
        let hit = &hits[0];
        assert_eq!(hit["repo"], ALPHA, "{query}: {hit}");
        assert_eq!(hit["resolved_commit"], sha, "{query}: {hit}");
        assert_eq!(hit["path"], "src/store.ts", "{query}: {hit}");
        assert_eq!(hit["lang"], "typescript", "{query}: {hit}");
        assert_eq!(hit["symbol"], symbol, "{query}: {hit}");
        assert_eq!(
            (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{query}: {hit}"
        );
        assert_reads_back(&fx, hit).await;
    }

    // Type aliases and interface methods are declarations, never implementations.
    for query in ["RefundFn", "Refunder.refund", "Other.refund"] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{query}: {d}");
    }
}

const TSX_COMPONENTS: &str = r#"// TSX_HEAD_MARKER 中文注释
import { helper } from "./helper";

// 返回 JSX 的具名组件
export function RefundCard({ amount }: { amount: number }) {
  return (
    <section className="refund">
      <h2>退款 {amount}</h2>
      <p>processing refund</p>
    </section>
  );
}

// 箭头组件
export const SummaryCard = () => (
  <div>
    <span>汇总</span>
  </div>
);

export function Page() {
  return <RefundCard amount={1} />;
}

// TSX_TAIL_MARKER
"#;

fn tsx_fixture() -> Fixture {
    let repos: support::Repos<'_> =
        &[(ALPHA, &[("src/components.tsx", TSX_COMPONENTS.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn tsx_component_reads_back() {
    let fx = tsx_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    for (query, symbol, start, end) in [
        ("RefundCard", "RefundCard", 4u64, 12u64),
        ("SummaryCard", "SummaryCard", 14, 19),
        ("Page", "Page", 21, 23),
    ] {
        let r = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(r["diagnostics"]["route"], "definition", "{query}: {r}");
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{query}: {r}");
        assert_eq!(r["diagnostics"]["warnings"], json!([]), "{query}: {r}");
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{query}: {r}");
        let hit = &hits[0];
        assert_eq!(hit["repo"], ALPHA, "{query}: {hit}");
        assert_eq!(hit["resolved_commit"], sha, "{query}: {hit}");
        assert_eq!(hit["path"], "src/components.tsx", "{query}: {hit}");
        assert_eq!(hit["lang"], "tsx", "{query}: {hit}");
        assert_eq!(hit["symbol"], symbol, "{query}: {hit}");
        assert_eq!(
            (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{query}: {hit}"
        );
        assert_reads_back(&fx, hit).await;
    }

    let component = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "RefundCard", "mode": "definition"}),
        )
        .await;
    let snippet = component["hits"][0]["snippet"].as_str().unwrap();
    assert!(snippet.contains("<h2>退款 {amount}</h2>"), "{component}");
    assert!(snippet.contains("</section>"), "{component}");
    let (_, _, expected) = read_back(&fx, &component["hits"][0]);
    assert!(
        expected
            .iter()
            .any(|l| l.contains("<h2>退款 {amount}</h2>")),
        "multiline JSX and Chinese text read back line by line: {expected:?}"
    );

    // Component use sites appear only in lexical results, never as extra definitions.
    let token = fx
        .search_ok(GOOD_TOKEN, json!({"query": "RefundCard", "mode": "token"}))
        .await;
    let token_hits = token["hits"].as_array().unwrap();
    assert!(
        token_hits.iter().any(|h| h["snippet"]
            .as_str()
            .unwrap()
            .contains("<RefundCard amount={1} />")),
        "use site stays lexically searchable: {token}"
    );
    assert!(
        token_hits.iter().all(|h| h["symbol"].is_null()),
        "token hits keep nullable symbol contract: {token}"
    );
    for query in ["helper", "Other.RefundCard"] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{query}: {d}");
    }
}

const LANG_REPO: &str = "example.com/acme/lang-split";

const SHARED_JS: &str = r#"// shared.js
export function sharedTarget(value) {
  return value;
}
"#;

const SHARED_TS: &str = r#"// shared.ts
export function sharedTarget(value: number): number {
  return value;
}
"#;

const SHARED_TSX: &str = r#"// shared.tsx
export function sharedTarget(value: number) {
  return <span>{value}</span>;
}
"#;

fn lang_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(
        LANG_REPO,
        &[
            ("src/shared.js", SHARED_JS.as_bytes()),
            ("src/shared.ts", SHARED_TS.as_bytes()),
            ("src/shared.tsx", SHARED_TSX.as_bytes()),
        ],
    )];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[LANG_REPO]).search_repos(Some(&[LANG_REPO]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn lang_separates_same_name_and_file_stem() {
    let fx = lang_fixture();
    fx.warm(GOOD_TOKEN, LANG_REPO).await;

    let all = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "sharedTarget", "mode": "definition"}),
        )
        .await;
    let mut lang_paths: Vec<(&str, &str)> = all["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["lang"].as_str().unwrap(), h["path"].as_str().unwrap()))
        .collect();
    lang_paths.sort();
    assert_eq!(
        lang_paths,
        vec![
            ("javascript", "src/shared.js"),
            ("tsx", "src/shared.tsx"),
            ("typescript", "src/shared.ts"),
        ],
        "same symbol and file stem stay distinct by lang: {all}"
    );

    for (lang, path) in [
        ("javascript", "src/shared.js"),
        ("typescript", "src/shared.ts"),
        ("tsx", "src/shared.tsx"),
    ] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": "sharedTarget", "mode": "definition", "lang": lang}),
            )
            .await;
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "lang={lang}: {r}");
        assert_eq!(hits[0]["lang"], lang, "{r}");
        assert_eq!(hits[0]["path"], path, "{r}");
        assert_eq!(hits[0]["symbol"], "sharedTarget", "{r}");
        assert_reads_back(&fx, &hits[0]).await;
    }
}

const BROKEN_REPO: &str = "example.com/acme/broken-langs";

const JS_BROKEN: &str = r#"// JS_BROKEN_HEAD
export function jsBrokenClean() {
  return "JS_BROKEN_CLEAN_BODY";
}

export function jsBrokenBad() {
  if ( {
    return "JS_BROKEN_BAD_BODY";
  }
}

// JS_BROKEN_TAIL
"#;

const TS_BROKEN: &str = r#"// TS_BROKEN_HEAD
export function tsBrokenClean(): string {
  return "TS_BROKEN_CLEAN_BODY";
}

export function tsBrokenBad(): string {
  if ( {
    return "TS_BROKEN_BAD_BODY";
  }
}

// TS_BROKEN_TAIL
"#;

const TSX_BROKEN: &str = r#"// TSX_BROKEN_HEAD
export function tsxBrokenClean() {
  return <div>TSX_BROKEN_CLEAN_BODY</div>;
}

export function tsxBrokenBad() {
  if ( {
    return "TSX_BROKEN_BAD_BODY";
  }
}

// TSX_BROKEN_TAIL
"#;

fn broken_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(
        BROKEN_REPO,
        &[
            ("js/broken.js", JS_BROKEN.as_bytes()),
            ("ts/broken.ts", TS_BROKEN.as_bytes()),
            ("tsx/broken.tsx", TSX_BROKEN.as_bytes()),
        ],
    )];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[BROKEN_REPO]).search_repos(Some(&[BROKEN_REPO]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn syntax_errors_keep_token_results_and_warn() {
    let fx = broken_fixture();
    fx.warm(GOOD_TOKEN, BROKEN_REPO).await;

    for (lang, path, clean_fn, bad_fn, head, clean, bad, tail) in [
        (
            "javascript",
            "js/broken.js",
            "jsBrokenClean",
            "jsBrokenBad",
            ("JS_BROKEN_HEAD", 1u64),
            ("JS_BROKEN_CLEAN_BODY", 3),
            ("JS_BROKEN_BAD_BODY", 8),
            ("JS_BROKEN_TAIL", 12),
        ),
        (
            "typescript",
            "ts/broken.ts",
            "tsBrokenClean",
            "tsBrokenBad",
            ("TS_BROKEN_HEAD", 1),
            ("TS_BROKEN_CLEAN_BODY", 3),
            ("TS_BROKEN_BAD_BODY", 8),
            ("TS_BROKEN_TAIL", 12),
        ),
        (
            "tsx",
            "tsx/broken.tsx",
            "tsxBrokenClean",
            "tsxBrokenBad",
            ("TSX_BROKEN_HEAD", 1),
            ("TSX_BROKEN_CLEAN_BODY", 3),
            ("TSX_BROKEN_BAD_BODY", 8),
            ("TSX_BROKEN_TAIL", 12),
        ),
    ] {
        for (word, marker_line) in [head, clean, bad, tail] {
            let r = fx
                .search_ok(
                    GOOD_TOKEN,
                    json!({"query": word, "mode": "token", "repos": [BROKEN_REPO]}),
                )
                .await;
            assert_eq!(r["diagnostics"]["warnings"], json!([]), "{word}: {r}");
            let hits = r["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "{word}: {r}");
            let hit = &hits[0];
            assert_eq!(hit["path"], path, "{word}: {hit}");
            assert_eq!(hit["lang"], lang, "{word}: {hit}");
            let start = hit["start_line"].as_u64().unwrap();
            let end = hit["end_line"].as_u64().unwrap();
            assert!(start <= marker_line && marker_line <= end, "{word}: {hit}");
            assert!(hit["snippet"].as_str().unwrap().contains(word), "{hit}");
            assert_reads_back(&fx, hit).await;
        }

        let clean_def = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": clean_fn, "mode": "definition", "repos": [BROKEN_REPO]}),
            )
            .await;
        let clean_hits = clean_def["hits"].as_array().unwrap();
        assert_eq!(clean_hits.len(), 1, "{clean_fn}: {clean_def}");
        assert_eq!(clean_hits[0]["path"], path, "{clean_fn}: {clean_def}");
        assert_eq!(clean_hits[0]["lang"], lang, "{clean_fn}: {clean_def}");
        assert!(clean_def["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")));
        assert_reads_back(&fx, &clean_hits[0]).await;

        let bad_def = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": bad_fn, "mode": "definition", "repos": [BROKEN_REPO]}),
            )
            .await;
        assert_eq!(
            bad_def["hits"],
            json!([]),
            "broken definition must not be guessed in {path}: {bad_def}"
        );
        assert!(bad_def["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")));
    }
}

const UPGRADE_REPO: &str = "example.com/acme/upgrade";

fn upgrade_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(
        UPGRADE_REPO,
        &[
            (
                "src/legacy.js",
                b"export function legacyJs(value) {\n  return value;\n}\n",
            ),
            (
                "src/legacy.ts",
                b"export function legacyTs(value: number): number {\n  return value;\n}\n",
            ),
            (
                "src/legacy.tsx",
                b"export function legacyTsx() {\n  return <div>legacy</div>;\n}\n",
            ),
        ],
    )];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[UPGRADE_REPO]).search_repos(Some(&[UPGRADE_REPO]));
    Fixture::new(repos, spec)
}

/// Rewrites one repo's persisted marker to the previous rule id and removes its chunks, so the
/// persisted index looks like an old-rule repo without JS/TS/TSX definitions.
fn poison_old_rules(cache_dir: &std::path::Path, repo: &str) {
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
        .search(&state_query, &TopDocs::with_limit(16).order_by_score())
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
    writer.delete_term(Term::from_field_text(field("repo"), repo));
    let mut new_state = TantivyDocument::new();
    new_state.add_text(field("kind"), "state");
    new_state.add_text(field("repo"), repo);
    new_state.add_text(field("file_key"), &state_key);
    new_state.add_text(field("commit"), &commit);
    new_state.add_text(field("rules"), "definitions-v2");
    new_state.add_text(field("stats"), &stats);
    writer.add_document(new_state).unwrap();
    writer.commit().unwrap();
}

#[tokio::test]
async fn rule_change_rebuilds_for_js_ts_tsx() {
    let fx = upgrade_fixture();
    fx.warm(GOOD_TOKEN, UPGRADE_REPO).await;
    let before = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "legacyTs", "mode": "definition", "repos": [UPGRADE_REPO]}),
        )
        .await;
    assert_eq!(before["hits"].as_array().unwrap().len(), 1, "{before}");

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_old_rules(cache_dir, UPGRADE_REPO))
        .await;
    fx.warm(GOOD_TOKEN, UPGRADE_REPO).await;
    fx.cache.schedule_search_repo(UPGRADE_REPO);
    fx.cache.search_index().wait_idle().await;

    for (name, lang, path, start, end) in [
        ("legacyJs", "javascript", "src/legacy.js", 1u64, 3u64),
        ("legacyTs", "typescript", "src/legacy.ts", 1, 3),
        ("legacyTsx", "tsx", "src/legacy.tsx", 1, 3),
    ] {
        let r = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": name, "mode": "definition", "repos": [UPGRADE_REPO]}),
            )
            .await;
        assert_eq!(r["diagnostics"]["coverage"], "ready", "{name}: {r}");
        assert_eq!(r["diagnostics"]["warnings"], json!([]), "{name}: {r}");
        let hits = r["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{name}: {r}");
        let hit = &hits[0];
        assert_eq!(hit["lang"], lang, "{name}: {hit}");
        assert_eq!(hit["path"], path, "{name}: {hit}");
        assert_eq!(hit["symbol"], name, "{name}: {hit}");
        assert_eq!(
            (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{name}: {hit}"
        );
        assert_reads_back(&fx, hit).await;
    }
}
