use gitfar_proto::*;
use serde_json::{json, Value};

/// Sorted `required` list of an object schema.
fn required(schema: &Value) -> Vec<String> {
    let mut r: Vec<String> = serde_json::from_value(schema["required"].clone()).unwrap();
    r.sort();
    r
}

#[test]
fn every_primitive_has_a_name_and_strict_params_schema() {
    let names: Vec<_> = Primitive::ALL.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["read", "grep", "list", "log", "show", "blame"]);

    for p in Primitive::ALL {
        let s = p.params_schema().to_value();
        assert_eq!(s["type"], json!("object"), "{}", p.name());
        assert_eq!(s["additionalProperties"], json!(false), "{}", p.name());
        assert!(required(&s).contains(&"repo".to_string()), "{}", p.name());
    }
}

#[test]
fn params_schema_reflects_required_fields() {
    assert_eq!(
        required(&Primitive::Show.params_schema().to_value()),
        ["repo", "rev"]
    );
    assert_eq!(
        required(&Primitive::Blame.params_schema().to_value()),
        ["end_line", "path", "repo", "start_line"]
    );
    let s = Primitive::Grep.params_schema().to_value();
    assert!(s.to_string().contains("\"count\""), "output_mode enum: {s}");
}

#[test]
fn every_primitive_exports_a_response_schema() {
    for p in Primitive::ALL {
        let s = p.response_schema().to_value();
        assert_eq!(
            required(&s),
            ["resolved_commit", "text", "truncated"],
            "{}",
            p.name()
        );
    }
    let read = Primitive::Read.response_schema().to_value();
    assert!(read["properties"].get("total_lines").is_some(), "{read}");
}

#[test]
fn search_request_schema_is_strict_and_declares_implemented_modes() {
    let s = schemars::schema_for!(SearchRequest).to_value();
    assert_eq!(s["type"], json!("object"));
    assert_eq!(s["additionalProperties"], json!(false));
    assert_eq!(required(&s), ["query"]);
    let text = s.to_string();
    for field in ["mode", "repos", "lang", "path_prefix", "k", "prefer"] {
        assert!(
            text.contains(&format!("\"{field}\"")),
            "missing {field}: {text}"
        );
    }
    for implemented in ["token", "definition", "words", "auto"] {
        assert!(
            text.contains(&format!("\"{implemented}\"")),
            "implemented mode missing: {text}"
        );
    }
    assert!(
        !text.contains("\"literal\""),
        "unimplemented mode declared: {text}"
    );
    assert_eq!(
        SearchMode::ALL,
        &[
            SearchMode::Token,
            SearchMode::Definition,
            SearchMode::Words,
            SearchMode::Auto
        ]
    );
    assert_eq!(SearchMode::default_mode().name(), "auto");
}

#[test]
fn search_response_schema_and_nullable_symbol() {
    let s = schemars::schema_for!(SearchResponse).to_value();
    assert_eq!(required(&s), ["diagnostics", "hits"]);
    let text = s.to_string();
    for field in [
        "repo",
        "resolved_commit",
        "path",
        "start_line",
        "end_line",
        "lang",
        "symbol",
        "snippet",
        "route",
        "warnings",
        "coverage",
    ] {
        assert!(
            text.contains(&format!("\"{field}\"")),
            "missing {field}: {text}"
        );
    }
    for value in [
        "token",
        "definition",
        "ready",
        "partial",
        "not_ready",
        "context_budget_truncated",
        "definition_coverage_incomplete",
    ] {
        assert!(
            text.contains(&format!("\"{value}\"")),
            "missing {value}: {text}"
        );
    }

    let response = SearchResponse {
        hits: vec![SearchHit {
            repo: "example.com/acme/x".into(),
            resolved_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 2,
            lang: "rust".into(),
            symbol: None,
            snippet: "fn a() {}\n".into(),
        }],
        diagnostics: SearchDiagnostics {
            route: SearchMode::Token,
            warnings: vec![SearchWarning::ContextBudgetTruncated],
            coverage: SearchCoverage::Partial,
        },
    };
    let v = serde_json::to_value(&response).unwrap();
    assert_eq!(v["hits"][0]["symbol"], Value::Null);
    assert_eq!(v["diagnostics"]["route"], "token");
    assert_eq!(v["diagnostics"]["coverage"], "partial");
    assert_eq!(
        v["diagnostics"]["warnings"],
        json!(["context_budget_truncated"])
    );
}

#[test]
fn search_request_validation_covers_shape_errors() {
    let ok = SearchRequest {
        query: "E_0042_00_07".into(),
        mode: Some(SearchMode::Token),
        repos: Some(vec!["example.com/acme/x".into()]),
        lang: None,
        path_prefix: None,
        k: Some(80),
        prefer: Some(SearchPrefer::Implementation),
    };
    ok.validate().unwrap();
    let bad = |q: &str, repos: Option<Vec<&str>>, k: Option<u32>| SearchRequest {
        query: q.into(),
        mode: None,
        repos: repos.map(|r| r.into_iter().map(str::to_owned).collect()),
        lang: None,
        path_prefix: None,
        k,
        prefer: None,
    };
    assert!(bad(" ", None, None).validate().is_err());
    assert!(bad("x", Some(vec![]), None).validate().is_err());
    assert!(bad("x", None, Some(0)).validate().is_err());
    assert!(bad("x", None, Some(81)).validate().is_err());
    assert_eq!(bad("x", None, None).k(), 8);
}
