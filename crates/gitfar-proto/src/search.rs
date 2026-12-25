//! Cross-repository `search_code` request and response (spec 面向客户端的约定).
//!
//! Deliberately separate from the single-repository `Primitive`/`Resume` types: a search
//! spans many repositories and every hit carries its own resolved commit.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const SEARCH_DEFAULT_K: u32 = 8;
pub const SEARCH_MAX_K: u32 = 80;
/// Candidates fetched before ranking/truncation; filters are applied before this limit.
pub const SEARCH_CANDIDATE_POOL: usize = 80;
/// Total Unicode scalar values allowed across returned snippets.
pub const SEARCH_SNIPPET_BUDGET: usize = 12_000;

/// Implemented search modes. Later tickets append variants; only implemented modes are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Token,
    Definition,
    Words,
    Auto,
    Literal,
}

impl SearchMode {
    /// Modes this build implements and may advertise to clients.
    pub const ALL: &'static [SearchMode] = &[
        SearchMode::Token,
        SearchMode::Definition,
        SearchMode::Words,
        SearchMode::Auto,
        SearchMode::Literal,
    ];

    pub fn name(self) -> &'static str {
        match self {
            SearchMode::Token => "token",
            SearchMode::Definition => "definition",
            SearchMode::Words => "words",
            SearchMode::Auto => "auto",
            SearchMode::Literal => "literal",
        }
    }

    pub fn default_mode() -> SearchMode {
        SearchMode::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchPrefer {
    Implementation,
    Tests,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchCoverage {
    Ready,
    Partial,
    NotReady,
}

/// Warnings explain fallback, lagging coverage and truncation without leaking rejected repos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchWarning {
    ContextBudgetTruncated,
    DefinitionCoverageIncomplete,
    AutoFallback,
    GlossaryConceptsOnly,
    LiteralVerificationPoolTruncated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    /// Non-blank query; literal modes preserve outer whitespace.
    pub query: String,
    /// Defaults to `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SearchMode>,
    /// Specific repository URLs. Absent searches every authorized indexed repository; an
    /// explicitly empty array is rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Repository-relative path prefix matched by whole path segments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    /// Number of segments to return, `1..=80`; defaults to 8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer: Option<SearchPrefer>,
}

impl SearchRequest {
    /// Request-shape checks independent of the repository inventory.
    pub fn validate(&self) -> Result<(), String> {
        if self.query.trim().is_empty() {
            return Err("query must not be blank".to_owned());
        }
        if self.repos.as_ref().is_some_and(Vec::is_empty) {
            return Err("repos must not be empty".to_owned());
        }
        if let Some(k) = self.k {
            if !(1..=SEARCH_MAX_K).contains(&k) {
                return Err(format!("k must be between 1 and {SEARCH_MAX_K}"));
            }
        }
        if self.lang.as_ref().is_some_and(|l| l.trim().is_empty()) {
            return Err("lang must not be blank".to_owned());
        }
        Ok(())
    }

    pub fn mode(&self) -> SearchMode {
        self.mode.unwrap_or_else(SearchMode::default_mode)
    }

    pub fn k(&self) -> usize {
        self.k.unwrap_or(SEARCH_DEFAULT_K) as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchHit {
    /// Canonical repository URL (`host/path`).
    pub repo: String,
    /// Full 40-hex commit the matching segment was read from.
    pub resolved_commit: String,
    /// Path within the repository at that commit.
    pub path: String,
    /// 1-based inclusive line numbers in the displayed snippet.
    pub start_line: u32,
    pub end_line: u32,
    pub lang: String,
    /// Nullable until syntax extraction populates names.
    #[schemars(required)]
    pub symbol: Option<String>,
    /// Continuous original text of the segment.
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchDiagnostics {
    /// The mode actually executed.
    pub route: SearchMode,
    pub warnings: Vec<SearchWarning>,
    pub coverage: SearchCoverage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub diagnostics: SearchDiagnostics,
}
