//! Persisted index encoding follows the search rules: exact identifiers and filter terms use
//! raw terms with basic postings only, name subwords carry freqs and positions for the phrase
//! boost, and body/doc/path words carry freqs for BM25.

mod support;

use serde_json::{json, Value};
use support::{ConfigSpec, Fixture, GOOD_TOKEN};
use tantivy::schema::{FieldType, IndexRecordOption};
use tantivy::Index;

const REPO: &str = "example.com/acme/encoding";

fn hit_paths(r: &Value) -> Vec<&str> {
    r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn exact_fields_use_basic_postings_and_behaviour_is_unchanged() {
    let files: Vec<(&str, &[u8])> = vec![
        (
            "src/retry.rs",
            b"pub fn retry_backoff() {\n    let code = \"E_0042_00_07\";\n}\n",
        ),
        (
            "src/policy.rs",
            b"impl RetryPolicy {\n    fn plan(&self) {\n        let retry_backoff = 1;\n    }\n}\n",
        ),
    ];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO]).search_repos(Some(&[REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, REPO).await;

    // Exercise every mode whose fields are encoded below through the real HTTP search path.
    let token = fx
        .search_ok(GOOD_TOKEN, json!({"query": "E_0042_00_07"}))
        .await;
    assert_eq!(token["diagnostics"]["route"], "token", "{token}");
    assert_eq!(hit_paths(&token), ["src/retry.rs"], "{token}");

    let definition = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "RetryPolicy.plan", "mode": "definition"}),
        )
        .await;
    assert_eq!(hit_paths(&definition), ["src/policy.rs"], "{definition}");
    assert_eq!(definition["hits"][0]["symbol"], "plan", "{definition}");

    let literal = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "let code = \"E_0042_00_07\";", "mode": "literal"}),
        )
        .await;
    assert_eq!(literal["diagnostics"]["route"], "literal", "{literal}");
    assert_eq!(hit_paths(&literal), ["src/retry.rs"], "{literal}");

    let words = fx
        .search_ok(GOOD_TOKEN, json!({"query": "retry backoff"}))
        .await;
    assert_eq!(words["diagnostics"]["route"], "words", "{words}");
    assert_eq!(
        hit_paths(&words),
        ["src/retry.rs", "src/policy.rs"],
        "{words}"
    );

    let index = Index::open_in_dir(fx.cache_dir.join("search")).unwrap();
    let schema = index.schema();
    let field = |name: &str| {
        let entry = schema.get_field_entry(schema.get_field(name).unwrap());
        match entry.field_type() {
            FieldType::Str(options) => {
                let indexing = options
                    .get_indexing_options()
                    .unwrap_or_else(|| panic!("{name} must be indexed"));
                (indexing.tokenizer().to_owned(), indexing.index_option())
            }
            other => panic!("{name} must be a text field, got {other:?}"),
        }
    };

    // Exact identifiers and lexical match terms store doc ids only: no positions or freqs.
    for name in ["tokens", "symbol", "symbol_folded", "owner", "owner_folded"] {
        assert_eq!(
            field(name),
            ("raw".to_owned(), IndexRecordOption::Basic),
            "{name} must use raw terms with basic postings"
        );
    }

    // only name_words needs positions (phrase boost); words fields keep freqs for BM25.
    assert_eq!(
        field("name_words"),
        (
            "whitespace".to_owned(),
            IndexRecordOption::WithFreqsAndPositions
        )
    );
    for name in ["doc_words", "body_words", "path_words"] {
        assert_eq!(
            field(name),
            ("whitespace".to_owned(), IndexRecordOption::WithFreqs),
            "{name} must keep freqs for BM25"
        );
    }
}
