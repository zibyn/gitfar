//! Definition search over HTTP `search_code` and `read` for Python, Go and Java:
//! real committed sources, owners, decorators/receivers, overloads and lexical fallback.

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

const PY_BILLING: &str = r#"# HEAD_BILLING_MARKER
# comment_only_word is not a definition
MODULE_TAG = "module"

def compute_total(amount):
    """Adds the processing fee."""
    return amount + 1

@trace
async def fetch_ledger():
    """Fetches the ledger."""
    return "ledger"

class Billing:
    """Billing service.

    Mentions process_refund and phantom_method in prose.
    """

    @trace
    def process_refund(self, amount):
        """Refund the amount."""
        return self._send(amount)

    def _send(self, amount):
        return amount

    def caller(self):
        phantom_method()
        return Billing.process_refund(self, 1)

TAIL_BILLING_MARKER = "tail"
"#;

fn py_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(ALPHA, &[("src/billing.py", PY_BILLING.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn python_decorated_method_reads_back() {
    let fx = py_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "process_refund", "mode": "definition"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["route"], "definition", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        1,
        "call and docstring must not add definitions: {r}"
    );
    let hit = &hits[0];
    assert_eq!(hit["repo"], ALPHA, "{hit}");
    assert_eq!(hit["resolved_commit"], sha, "{hit}");
    assert_eq!(hit["path"], "src/billing.py", "{hit}");
    assert_eq!(hit["lang"], "python", "{hit}");
    assert_eq!(hit["symbol"], "process_refund", "{hit}");
    assert_eq!(
        (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
        (Some(20), Some(23)),
        "decorator line is part of the definition range: {hit}"
    );
    assert_reads_back(&fx, hit).await;

    let qualified = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Billing.process_refund", "mode": "definition"}),
        )
        .await;
    let qhits = qualified["hits"].as_array().unwrap();
    assert_eq!(qhits.len(), 1, "{qualified}");
    assert_eq!(qhits[0]["start_line"], 20, "{qualified}");
    assert_eq!(qhits[0]["end_line"], 23, "{qualified}");
    assert_eq!(qhits[0]["symbol"], "process_refund", "{qualified}");
    assert_reads_back(&fx, &qhits[0]).await;

    // Module functions, decorators and async functions are definitions too.
    for (name, start, end) in [
        ("compute_total", 5u64, 7u64),
        ("fetch_ledger", 9, 12),
        ("_send", 25, 26),
    ] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": name, "mode": "definition"}))
            .await;
        let dhits = d["hits"].as_array().unwrap();
        assert_eq!(dhits.len(), 1, "{name}: {d}");
        let dh = &dhits[0];
        assert_eq!(dh["lang"], "python", "{name}: {dh}");
        assert_eq!(dh["symbol"], name, "{name}: {dh}");
        assert_eq!(
            (dh["start_line"].as_u64(), dh["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{name}: {dh}"
        );
        assert_reads_back(&fx, dh).await;
    }

    // Owner qualification selects the class's method, not other owners.
    let other_class = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Other.process_refund", "mode": "definition"}),
        )
        .await;
    assert_eq!(other_class["hits"], json!([]), "{other_class}");

    // Only call sites, comments or docstring prose mention these names.
    for name in ["phantom_method", "comment_only_word"] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": name, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{name}: {d}");
    }
}

const GO_BILLING: &str = r#"// HEAD_GO_MARKER
package billing

// Refunder is implemented by clients.
type Refunder interface {
	Refund(amount int) error
}

type Client struct{}
type Ledger struct{}

// Normalize adjusts an amount.
func Normalize(amount int) int {
	return amount
}

// Refund sends money back to a client.
func (c Client) Refund(amount int) error {
	return c.send(amount)
}

func (l *Ledger) Refund(amount int) error {
	return l.send(amount)
}

func (c *Client) caller() error {
	return c.Refund(1)
}

const TAIL_GO_MARKER = "tail"
"#;

fn go_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(ALPHA, &[("billing/client.go", GO_BILLING.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn go_receiver_qualifies_method() {
    let fx = go_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    let r = fx
        .search_ok(GOOD_TOKEN, json!({"query": "Refund", "mode": "definition"}))
        .await;
    assert_eq!(r["diagnostics"]["route"], "definition", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    let hits = r["hits"].as_array().unwrap();
    let coords: Vec<(&str, u64, u64, &str)> = hits
        .iter()
        .map(|h| {
            (
                h["symbol"].as_str().unwrap(),
                h["start_line"].as_u64().unwrap(),
                h["end_line"].as_u64().unwrap(),
                h["lang"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        coords,
        vec![
            ("Refund", 17, 20, "go"),
            ("Refund", 22, 24, "go"),
        ],
        "value and pointer receiver implementations only; interface signature and calls excluded: {r}"
    );
    for hit in hits {
        assert_eq!(hit["repo"], ALPHA, "{hit}");
        assert_eq!(hit["resolved_commit"], sha, "{hit}");
        assert_eq!(hit["path"], "billing/client.go", "{hit}");
        assert_reads_back(&fx, hit).await;
    }

    for (query, start, end) in [
        ("Client.Refund", 17u64, 20u64),
        ("Ledger.Refund", 22, 24),
        ("Normalize", 12, 15),
    ] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        let dhits = d["hits"].as_array().unwrap();
        assert_eq!(dhits.len(), 1, "{query}: {d}");
        let hit = &dhits[0];
        assert_eq!(
            hit["symbol"],
            query.rsplit('.').next().unwrap(),
            "{query}: {hit}"
        );
        assert_eq!(hit["lang"], "go", "{query}: {hit}");
        assert_eq!(
            (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
            (Some(start), Some(end)),
            "{query}: {hit}"
        );
        assert_reads_back(&fx, hit).await;
    }

    // Interface signatures and calls are not implementations.
    for query in ["Refunder.Refund", "Other.Refund", "Ghost.Search"] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{query}: {d}");
    }
}

const JAVA_BILLING: &str = r#"// HEAD_JAVA_MARKER
package billing;

interface Refunder {
    void processRefund(int amount);
}

abstract class Base {
    abstract void processRefund(int amount);
}

// processRefund comment_only_word
class Billing {
    /** Processes a refund by amount. */
    void processRefund(int amount) {
        send(amount);
    }

    /** Processes a refund by id and amount. */
    void processRefund(String id, int amount) {
        send(amount, id);
    }

    void caller(Billing billing) {
        billing.processRefund(1);
        billing.processRefund("a", 2);
    }

    void send() {}
}

// TAIL_JAVA_MARKER
"#;

fn java_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(ALPHA, &[("src/Billing.java", JAVA_BILLING.as_bytes())])];
    let spec = ConfigSpec::new(&["example.com/acme"], &[ALPHA]).search_repos(Some(&[ALPHA]));
    Fixture::new(repos, spec)
}

#[tokio::test]
async fn java_overloads_keep_distinct_lines() {
    let fx = java_fixture();
    fx.warm(GOOD_TOKEN, ALPHA).await;
    let sha = fx.sha(ALPHA);

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "processRefund", "mode": "definition"}),
        )
        .await;
    assert_eq!(r["diagnostics"]["route"], "definition", "{r}");
    assert_eq!(r["diagnostics"]["coverage"], "ready", "{r}");
    assert_eq!(r["diagnostics"]["warnings"], json!([]), "{r}");
    let hits = r["hits"].as_array().unwrap();
    let coords: Vec<(&str, u64, u64, &str)> = hits
        .iter()
        .map(|h| {
            (
                h["symbol"].as_str().unwrap(),
                h["start_line"].as_u64().unwrap(),
                h["end_line"].as_u64().unwrap(),
                h["lang"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        coords,
        vec![
            ("processRefund", 14, 17, "java"),
            ("processRefund", 19, 22, "java"),
        ],
        "both concrete overloads stay distinct; interface, abstract and calls excluded: {r}"
    );
    for hit in hits {
        assert_eq!(hit["repo"], ALPHA, "{hit}");
        assert_eq!(hit["resolved_commit"], sha, "{hit}");
        assert_eq!(hit["path"], "src/Billing.java", "{hit}");
        assert_reads_back(&fx, hit).await;
    }

    let qualified = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Billing.processRefund", "mode": "definition"}),
        )
        .await;
    let qhits = qualified["hits"].as_array().unwrap();
    assert_eq!(qhits.len(), 2, "{qualified}");
    assert_eq!(
        qhits
            .iter()
            .map(|h| (
                h["start_line"].as_u64().unwrap(),
                h["end_line"].as_u64().unwrap()
            ))
            .collect::<Vec<_>>(),
        vec![(14, 17), (19, 22)],
        "{qualified}"
    );

    let caller = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "Billing.caller", "mode": "definition"}),
        )
        .await;
    let chits = caller["hits"].as_array().unwrap();
    assert_eq!(chits.len(), 1, "{caller}");
    assert_eq!(
        (
            chits[0]["start_line"].as_u64(),
            chits[0]["end_line"].as_u64()
        ),
        (Some(24), Some(27)),
        "{caller}"
    );

    // Pure declarations, other owners and comment-only prose are never implementations.
    for query in [
        "Refunder.processRefund",
        "Base.processRefund",
        "Other.processRefund",
        "comment_only_word",
    ] {
        let d = fx
            .search_ok(GOOD_TOKEN, json!({"query": query, "mode": "definition"}))
            .await;
        assert_eq!(d["hits"], json!([]), "{query}: {d}");
    }
}

const FILTER_ALPHA: &str = "example.com/acme/filter-alpha";
const FILTER_BETA: &str = "example.com/acme/filter-beta";
const FILTER_GAMMA: &str = "example.com/acme/filter-gamma";

fn filter_fixture() -> Fixture {
    let mut alpha_files: Vec<(String, Vec<u8>)> = (0..90)
        .map(|i| {
            (
                format!("bulk/b{i:02}.py"),
                format!("def shared_target():\n    return {i}\n").into_bytes(),
            )
        })
        .collect();
    alpha_files.push((
        "src/visible.py".to_owned(),
        b"def shared_target():\n    return \"visible\"\n".to_vec(),
    ));
    let alpha_refs: Vec<(&str, &[u8])> = alpha_files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    let beta_files: Vec<(&str, &[u8])> = vec![(
        "cmd/tool.go",
        b"package tool\n\nfunc shared_target() int {\n\treturn 1\n}\n",
    )];
    let gamma_files: Vec<(&str, &[u8])> = vec![(
        "app/Tool.java",
        b"class Tool {\n    int shared_target() {\n        return 1;\n    }\n}\n",
    )];
    let repos: Vec<support::RepoSpec<'_>> = vec![
        (FILTER_ALPHA, &alpha_refs),
        (FILTER_BETA, &beta_files),
        (FILTER_GAMMA, &gamma_files),
    ];
    let spec = ConfigSpec::new(
        &["example.com/acme"],
        &[FILTER_ALPHA, FILTER_BETA, FILTER_GAMMA],
    )
    .search_repos(Some(&[FILTER_ALPHA, FILTER_BETA, FILTER_GAMMA]));
    Fixture::new(&repos, spec)
}

#[tokio::test]
async fn lang_and_path_prefix_filter_before_candidate_pool() {
    let fx = filter_fixture();
    fx.warm(GOOD_TOKEN, FILTER_ALPHA).await;
    fx.warm(GOOD_TOKEN, FILTER_BETA).await;
    fx.warm(GOOD_TOKEN, FILTER_GAMMA).await;

    let go = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "shared_target", "mode": "definition", "lang": "go"}),
        )
        .await;
    let go_hits = go["hits"].as_array().unwrap();
    assert_eq!(
        go_hits.len(),
        1,
        "lang=go picks the Go definition across repos: {go}"
    );
    assert_eq!(go_hits[0]["repo"], FILTER_BETA, "{go}");
    assert_eq!(go_hits[0]["path"], "cmd/tool.go", "{go}");
    assert_eq!(go_hits[0]["lang"], "go", "{go}");
    assert_eq!(go_hits[0]["symbol"], "shared_target", "{go}");
    assert_reads_back(&fx, &go_hits[0]).await;

    let java = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "shared_target", "mode": "definition", "lang": "java"}),
        )
        .await;
    let java_hits = java["hits"].as_array().unwrap();
    assert_eq!(java_hits.len(), 1, "{java}");
    assert_eq!(java_hits[0]["repo"], FILTER_GAMMA, "{java}");
    assert_eq!(java_hits[0]["path"], "app/Tool.java", "{java}");
    assert_eq!(java_hits[0]["lang"], "java", "{java}");
    assert_reads_back(&fx, &java_hits[0]).await;

    let python_src = fx
        .search_ok(
            GOOD_TOKEN,
            json!({
                "query": "shared_target",
                "mode": "definition",
                "lang": "python",
                "path_prefix": "src"
            }),
        )
        .await;
    let ps_hits = python_src["hits"].as_array().unwrap();
    assert_eq!(ps_hits.len(), 1, "{python_src}");
    assert_eq!(ps_hits[0]["repo"], FILTER_ALPHA, "{python_src}");
    assert_eq!(ps_hits[0]["path"], "src/visible.py", "{python_src}");
    assert_eq!(ps_hits[0]["lang"], "python", "{python_src}");
    assert_reads_back(&fx, &ps_hits[0]).await;

    // path_prefix alone also excludes the 90 bulk candidates before the candidate cut.
    let prefixed = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "shared_target", "mode": "definition", "path_prefix": "src"}),
        )
        .await;
    let p_hits = prefixed["hits"].as_array().unwrap();
    assert_eq!(p_hits.len(), 1, "{prefixed}");
    assert_eq!(p_hits[0]["path"], "src/visible.py", "{prefixed}");

    let other_lang = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "shared_target", "mode": "definition", "lang": "rust"}),
        )
        .await;
    assert_eq!(other_lang["hits"], json!([]), "{other_lang}");
}

const EDGE_CLEAN: &str = "example.com/acme/edge-clean";
const EDGE_BROKEN: &str = "example.com/acme/edge-broken";

const PY_CLEAN: &str = r#"# PY_HEAD_MARKER

def py_clean_fn():
    return "PY_CLEAN_BODY"

# PY_TAIL_MARKER
"#;

const GO_CLEAN: &str = r#"// GO_HEAD_MARKER
package clean

func GoClean() {
	println("GO_CLEAN_BODY")
}

// GO_TAIL_MARKER
"#;

const JAVA_CLEAN: &str = r#"// JAVA_HEAD_MARKER

class Clean {
    int cleanMethod() {
        return 1;
    }
}

// JAVA_TAIL_MARKER
"#;

const PY_BROKEN: &str = r#"# PY_BROKEN_HEAD

def py_broken_clean():
    return "PY_BROKEN_CLEAN_BODY"

def py_broken_bad():
    if True
        return "PY_BROKEN_BAD_BODY"

# PY_BROKEN_TAIL
"#;

const GO_BROKEN: &str = r#"// GO_BROKEN_HEAD
package broken

func GoBrokenClean() {
	println("GO_BROKEN_CLEAN_BODY")
}

func GoBrokenBad() {
	if {
		println("GO_BROKEN_BAD_BODY")
	}
}

// GO_BROKEN_TAIL
"#;

const JAVA_BROKEN: &str = r#"// JAVA_BROKEN_HEAD
class Broken {
    String javaBrokenClean() {
        return "JAVA_BROKEN_CLEAN_BODY";
    }

    String javaBrokenBad() {
        if () {
            return "JAVA_BROKEN_BAD_BODY";
        }
    }
}

// JAVA_BROKEN_TAIL
"#;

fn edge_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[
        (
            EDGE_CLEAN,
            &[
                ("py/clean.py", PY_CLEAN.as_bytes()),
                ("go/clean.go", GO_CLEAN.as_bytes()),
                ("java/Clean.java", JAVA_CLEAN.as_bytes()),
            ],
        ),
        (
            EDGE_BROKEN,
            &[
                ("py/broken.py", PY_BROKEN.as_bytes()),
                ("go/broken.go", GO_BROKEN.as_bytes()),
                ("java/Broken.java", JAVA_BROKEN.as_bytes()),
            ],
        ),
    ];
    let spec = ConfigSpec::new(&["example.com/acme"], &[EDGE_CLEAN, EDGE_BROKEN])
        .search_repos(Some(&[EDGE_CLEAN, EDGE_BROKEN]));
    Fixture::new(repos, spec)
}

async fn assert_token_marker(
    fx: &Fixture,
    repo: &str,
    word: &str,
    path: &str,
    lang: &str,
    marker_line: u64,
) {
    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": word, "mode": "token", "repos": [repo]}),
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
    assert_reads_back(fx, hit).await;
}

async fn assert_broken_file(
    fx: &Fixture,
    lang: &str,
    path: &str,
    clean_fn: &str,
    bad_fn: &str,
    words: &[(&str, u64)],
) {
    for (word, marker_line) in words {
        assert_token_marker(fx, EDGE_BROKEN, word, path, lang, *marker_line).await;
    }

    let clean = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": clean_fn, "mode": "definition", "repos": [EDGE_BROKEN]}),
        )
        .await;
    let clean_hits = clean["hits"].as_array().unwrap();
    assert_eq!(clean_hits.len(), 1, "{clean_fn} in broken {path}: {clean}");
    assert_eq!(clean_hits[0]["path"], path, "{clean_fn}: {clean}");
    assert_eq!(clean_hits[0]["lang"], lang, "{clean_fn}: {clean}");
    assert_reads_back(fx, &clean_hits[0]).await;
    assert!(
        clean["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")),
        "{clean_fn}: {clean}"
    );

    let bad = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": bad_fn, "mode": "definition", "repos": [EDGE_BROKEN]}),
        )
        .await;
    assert_eq!(
        bad["hits"],
        json!([]),
        "broken node must not be guessed as a definition in {path}: {bad}"
    );
    assert!(
        bad["diagnostics"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("definition_coverage_incomplete")),
        "{bad}"
    );
}

#[tokio::test]
async fn edges_stay_lexical_and_syntax_errors_fall_back_in_all_languages() {
    let fx = edge_fixture();
    fx.warm(GOOD_TOKEN, EDGE_CLEAN).await;
    fx.warm(GOOD_TOKEN, EDGE_BROKEN).await;

    // Head and tail text around definitions stays lexically searchable in all three languages.
    for (word, path, lang, line) in [
        ("PY_HEAD_MARKER", "py/clean.py", "python", 1u64),
        ("PY_TAIL_MARKER", "py/clean.py", "python", 6),
        ("GO_HEAD_MARKER", "go/clean.go", "go", 1),
        ("GO_TAIL_MARKER", "go/clean.go", "go", 8),
        ("JAVA_HEAD_MARKER", "java/Clean.java", "java", 1),
        ("JAVA_TAIL_MARKER", "java/Clean.java", "java", 9),
    ] {
        assert_token_marker(&fx, EDGE_CLEAN, word, path, lang, line).await;
    }
    // The definitions themselves are clean and warning-free.
    for (name, path, lang) in [
        ("py_clean_fn", "py/clean.py", "python"),
        ("GoClean", "go/clean.go", "go"),
        ("cleanMethod", "java/Clean.java", "java"),
    ] {
        let d = fx
            .search_ok(
                GOOD_TOKEN,
                json!({"query": name, "mode": "definition", "repos": [EDGE_CLEAN]}),
            )
            .await;
        let hits = d["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{name}: {d}");
        assert_eq!(hits[0]["path"], path, "{name}: {d}");
        assert_eq!(hits[0]["lang"], lang, "{name}: {d}");
        assert_eq!(d["diagnostics"]["warnings"], json!([]), "{name}: {d}");
    }

    // Broken syntax keeps lexical coverage, warns, and never guesses the broken definition.
    assert_broken_file(
        &fx,
        "python",
        "py/broken.py",
        "py_broken_clean",
        "py_broken_bad",
        &[
            ("PY_BROKEN_HEAD", 1),
            ("PY_BROKEN_CLEAN_BODY", 4),
            ("PY_BROKEN_BAD_BODY", 8),
            ("PY_BROKEN_TAIL", 10),
        ],
    )
    .await;
    assert_broken_file(
        &fx,
        "go",
        "go/broken.go",
        "GoBrokenClean",
        "GoBrokenBad",
        &[
            ("GO_BROKEN_HEAD", 1),
            ("GO_BROKEN_CLEAN_BODY", 5),
            ("GO_BROKEN_BAD_BODY", 10),
            ("GO_BROKEN_TAIL", 14),
        ],
    )
    .await;
    assert_broken_file(
        &fx,
        "java",
        "java/Broken.java",
        "javaBrokenClean",
        "javaBrokenBad",
        &[
            ("JAVA_BROKEN_HEAD", 1),
            ("JAVA_BROKEN_CLEAN_BODY", 4),
            ("JAVA_BROKEN_BAD_BODY", 9),
            ("JAVA_BROKEN_TAIL", 14),
        ],
    )
    .await;
}

const UPGRADE_REPO: &str = "example.com/acme/upgrade";

fn upgrade_fixture() -> Fixture {
    let repos: support::Repos<'_> = &[(
        UPGRADE_REPO,
        &[
            ("src/legacy.py", b"def legacy_python():\n    return 1\n"),
            (
                "src/legacy.go",
                b"package legacy\n\nfunc LegacyGo() int {\n\treturn 1\n}\n",
            ),
            (
                "src/Legacy.java",
                b"class Legacy {\n    int legacyJava() {\n        return 1;\n    }\n}\n",
            ),
        ],
    )];
    let spec =
        ConfigSpec::new(&["example.com/acme"], &[UPGRADE_REPO]).search_repos(Some(&[UPGRADE_REPO]));
    Fixture::new(repos, spec)
}

/// Rewrites one repo's persisted marker to the previous rule id and removes its chunks, so the
/// persisted index looks like an old-rule repo without definitions for the new languages.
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
    new_state.add_text(field("rules"), "definitions-v1");
    new_state.add_text(field("stats"), &stats);
    writer.add_document(new_state).unwrap();
    writer.commit().unwrap();
}

#[tokio::test]
async fn rule_upgrade_rebuilds_existing_repo_and_extracts_new_languages() {
    let fx = upgrade_fixture();
    fx.warm(GOOD_TOKEN, UPGRADE_REPO).await;

    let fx = fx
        .reopen_cache_after(|cache_dir| poison_old_rules(cache_dir, UPGRADE_REPO))
        .await;
    fx.warm(GOOD_TOKEN, UPGRADE_REPO).await;
    fx.cache.schedule_search_repo(UPGRADE_REPO);
    fx.cache.search_index().wait_idle().await;

    for (name, lang, path, start, end) in [
        ("legacy_python", "python", "src/legacy.py", 1u64, 2u64),
        ("LegacyGo", "go", "src/legacy.go", 3, 5),
        ("legacyJava", "java", "src/Legacy.java", 2, 4),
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
