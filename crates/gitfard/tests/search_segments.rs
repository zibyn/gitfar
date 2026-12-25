//! Segment size budgets at the HTTP `search_code` seam.

mod support;

use serde_json::json;
use support::{ConfigSpec, Fixture, GOOD_TOKEN};

const REPO: &str = "example.com/acme/segments";

#[tokio::test]
async fn segment_budget_counts_line_endings_and_keeps_full_lines() {
    // 53 lines of 60 characters plus '\n' each: 3,180 characters without line endings but
    // 3,233 characters with them, so the newline-inclusive budget must split the file.
    let mut file = String::new();
    for i in 0..53 {
        let line = format!("refund retry {i:03} {}", "x".repeat(43));
        assert_eq!(line.chars().count(), 60);
        file.push_str(&line);
        file.push('\n');
    }
    assert_eq!(file.chars().count(), 53 * 61);

    let files: Vec<(&str, &[u8])> = vec![("src/long.txt", file.as_bytes())];
    let repos: Vec<support::RepoSpec<'_>> = vec![(REPO, &files)];
    let spec = ConfigSpec::new(&["example.com/acme"], &[REPO]).search_repos(Some(&[REPO]));
    let fx = Fixture::new(&repos, spec);
    fx.warm(GOOD_TOKEN, REPO).await;

    let r = fx
        .search_ok(
            GOOD_TOKEN,
            json!({"query": "refund retry", "mode": "words", "k": 8}),
        )
        .await;
    let hits = r["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "{r}");
    for hit in hits {
        assert_eq!(hit["path"], "src/long.txt", "{r}");
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(
            snippet.chars().count() <= 3200,
            "segment includes line endings and stays within 3,200 characters ({} chars): {r}",
            snippet.chars().count()
        );
        assert!(snippet.ends_with('\n'), "whole lines preserved: {hit}");
        let lines = snippet.split_inclusive('\n').count() as u64;
        assert_eq!(
            hit["end_line"].as_u64().unwrap() - hit["start_line"].as_u64().unwrap() + 1,
            lines,
            "line range matches the snippet: {hit}"
        );
    }

    let mut ordered: Vec<&serde_json::Value> = hits.iter().collect();
    ordered.sort_by_key(|h| h["start_line"].as_u64().unwrap());
    assert_eq!(ordered[0]["start_line"], 1, "{r}");
    for pair in ordered.windows(2) {
        assert_eq!(
            pair[0]["end_line"].as_u64().unwrap() + 1,
            pair[1]["start_line"].as_u64().unwrap(),
            "segments cover the file without gaps or overlap: {r}"
        );
    }
    let rebuilt: String = ordered
        .iter()
        .map(|h| h["snippet"].as_str().unwrap())
        .collect();
    assert_eq!(rebuilt, file, "snippets reconstruct the complete file: {r}");
}
