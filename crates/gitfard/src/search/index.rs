//! Embedded Tantivy index: one writer, manual reader reload, whole-repo replacement, incremental
//! file updates and pre-truncation repo/lang/path filtering.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use gix::ObjectId;
use tantivy::collector::{DocSetCollector, TopDocs};
use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, TermQuery,
    TermSetQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TantivyDocument, TextFieldIndexing,
    TextOptions, Value as _, STRING,
};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term};

use super::text;

const NAME_WEIGHT: f32 = 3.0;
const DOC_WEIGHT: f32 = 1.2;
const BODY_WEIGHT: f32 = 1.0;
const PATH_WEIGHT: f32 = 0.55;
const DISMAX_TIE_BREAKER: f32 = 0.05;
const PHRASE_BOOST: f32 = 1.5;
const PREFER_IMPLEMENTATION_TEST_FACTOR: f32 = 0.55;
const PREFER_TESTS_TEST_FACTOR: f32 = 1.8;
/// Moderately pushes later segments of the same file behind other files' hits.
const SAME_FILE_FACTOR: f32 = 0.5;
/// Optional bonus for boundary words of a `literal` query (left/right edge words).
const LITERAL_BOUNDARY_BOOST: f32 = 2.0;

#[derive(Clone, Copy)]
struct Fields {
    repo: Field,
    kind: Field,
    path: Field,
    lang: Field,
    tokens: Field,
    path_prefixes: Field,
    start_line: Field,
    end_line: Field,
    snippet: Field,
    blob_oid: Field,
    symbol: Field,
    symbol_folded: Field,
    owner: Field,
    owner_folded: Field,
    doc: Field,
    is_test: Field,
    is_definition: Field,
    commit: Field,
    rules: Field,
    stats: Field,
    file_key: Field,
    name_words: Field,
    doc_words: Field,
    body_words: Field,
    path_words: Field,
    /// Optional case-sensitive snippet trigrams; present only on a `tri`-capable schema.
    tri: Option<Field>,
}

impl Fields {
    fn new(schema: &Schema) -> Result<Fields, String> {
        let f = |name: &str| {
            schema
                .get_field(name)
                .map_err(|e| format!("search index schema: {e}"))
        };
        Ok(Fields {
            repo: f("repo")?,
            kind: f("kind")?,
            path: f("path")?,
            lang: f("lang")?,
            tokens: f("tokens")?,
            path_prefixes: f("path_prefixes")?,
            start_line: f("start_line")?,
            end_line: f("end_line")?,
            snippet: f("snippet")?,
            blob_oid: f("blob_oid")?,
            symbol: f("symbol")?,
            symbol_folded: f("symbol_folded")?,
            owner: f("owner")?,
            owner_folded: f("owner_folded")?,
            doc: f("doc")?,
            is_test: f("is_test")?,
            is_definition: f("is_definition")?,
            commit: f("commit")?,
            rules: f("rules")?,
            stats: f("stats")?,
            file_key: f("file_key")?,
            name_words: f("name_words")?,
            doc_words: f("doc_words")?,
            body_words: f("body_words")?,
            path_words: f("path_words")?,
            tri: schema.get_field("tri").ok(),
        })
    }
}

fn stored_text() -> TextOptions {
    TextOptions::default().set_stored()
}

fn raw_terms() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_index_option(IndexRecordOption::Basic),
    )
}

fn exact_terms() -> TextOptions {
    raw_terms().set_stored()
}

fn words_terms() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("whitespace")
            .set_index_option(IndexRecordOption::WithFreqs),
    )
}

fn name_words_terms() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("whitespace")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    )
}

fn trigram_terms() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_index_option(IndexRecordOption::Basic),
    )
}

fn build_schema(trigrams: bool) -> Schema {
    let mut b = Schema::builder();
    let stored_string = || STRING | tantivy::schema::STORED;
    let stored_u64 = || NumericOptions::default().set_stored().set_fast();
    let definition_u64 = || {
        NumericOptions::default()
            .set_stored()
            .set_fast()
            .set_indexed()
    };
    b.add_text_field("repo", stored_string());
    b.add_text_field("kind", STRING);
    b.add_text_field("path", stored_string());
    b.add_text_field("lang", stored_string());
    b.add_text_field("tokens", raw_terms());
    b.add_text_field("path_prefixes", STRING);
    b.add_u64_field("start_line", stored_u64());
    b.add_u64_field("end_line", stored_u64());
    b.add_text_field("snippet", stored_text());
    b.add_text_field("blob_oid", stored_string());
    b.add_text_field("symbol", exact_terms());
    b.add_text_field("symbol_folded", raw_terms());
    b.add_text_field("owner", exact_terms());
    b.add_text_field("owner_folded", raw_terms());
    b.add_text_field("doc", stored_text());
    b.add_u64_field("is_test", stored_u64());
    b.add_u64_field("is_definition", definition_u64());
    b.add_text_field("commit", stored_string());
    b.add_text_field("rules", stored_string());
    b.add_text_field("stats", stored_text());
    // Unambiguous key for one chunk file (`file:<url-len>:<url>:<path>`), and the single repo
    // state marker (`state:<url-len>:<url>`).
    b.add_text_field("file_key", STRING);
    b.add_text_field("name_words", name_words_terms());
    b.add_text_field("doc_words", words_terms());
    b.add_text_field("body_words", words_terms());
    b.add_text_field("path_words", words_terms());
    if trigrams {
        b.add_text_field("tri", trigram_terms());
    }
    b.build()
}

/// Unambiguous key combining canonical URL and repository-relative path.
fn file_key(url: &str, path: &str) -> String {
    format!("file:{}:{url}:{path}", url.len())
}

/// Unique key of the per-repo state marker.
fn repo_key(url: &str) -> String {
    format!("state:{}:{url}", url.len())
}

/// Bounded writer resources from `[search]`.
#[derive(Debug, Clone, Copy)]
pub struct WriterLimits {
    pub threads: usize,
    pub memory: u64,
}

/// Result of opening a persisted index without ever discarding an incompatible directory.
pub enum OpenExisting {
    Missing,
    /// The persisted schema lacks current fields; rebuild side by side, keeping the old directory.
    Incompatible,
    Ready(Box<Engine>),
}

pub struct Engine {
    writer: IndexWriter,
    reader: IndexReader,
    f: Fields,
    /// Rule marker matching this engine's schema capability.
    rules: &'static str,
    /// A commit failed ambiguously or the reader could not be reloaded; reload or reopen before
    /// computing the next diff.
    unsettled: bool,
}

#[derive(Clone)]
pub struct Snapshot {
    searcher: tantivy::Searcher,
    f: Fields,
}

pub struct RepoState {
    pub commit: String,
    pub rules: String,
    pub stats: Stats,
}

impl RepoState {
    /// Files whose syntax was partially or wholly unreliable and only lexically covered.
    pub fn syntax_fallback_files(&self) -> u64 {
        self.stats.syntax_fallback
    }
}

/// One persisted segment selected for pre-switch sample read-back against Git.
pub struct SampleChunk {
    pub repo: String,
    pub path: String,
    pub blob_oid: String,
    pub start_line: u32,
    pub end_line: u32,
    pub snippet: String,
}

/// Aggregated indexing skip reasons and state markers from one reader view.
#[derive(Default)]
pub struct IndexSummary {
    pub repo_states: BTreeMap<String, RepoState>,
    pub skipped: BTreeMap<String, u64>,
}

#[derive(Clone)]
pub struct DefinitionQuery {
    pub name_exact: String,
    pub name_folded: String,
    pub owner_exact: Option<String>,
    pub owner_folded: Option<String>,
}

/// `words` query built at query time from the question and current glossary.
#[derive(Clone)]
pub struct WordsQuery {
    /// Strict concepts, each a list of term variants (one variant for a query word).
    pub concepts: Vec<Vec<String>>,
    /// Glossary concepts matched in the question, used only when strict matching has zero hits.
    pub glossary_concepts: Vec<Vec<String>>,
    /// Ordered name subwords (2..=5) for the unexpanded phrase boost.
    pub phrase: Option<Vec<String>>,
}

/// `literal` prefilter conditions. The raw query is the final verbatim check; required terms
/// are full words bounded on both sides inside the query, boost terms touch a query edge.
#[derive(Clone)]
pub struct LiteralQuery {
    pub text: String,
    pub required: Vec<String>,
    pub boost: Vec<String>,
    /// No bounded internal full word exists, so only a `tri`-capable schema can prefilter it.
    pub trigrams_required: bool,
    /// The whole raw query is one complete full word (used for actionable hints).
    pub single_word: bool,
}

#[derive(Clone)]
pub enum QueryMatcher {
    Token { tokens: Vec<String> },
    Definition(DefinitionQuery),
    Words(WordsQuery),
    Literal(LiteralQuery),
}

pub struct QueryInput {
    /// Authorised target repos, used as a mandatory term-set filter.
    pub repos: Vec<String>,
    pub matcher: QueryMatcher,
    pub lang: Option<String>,
    pub path_prefix: Option<String>,
    /// `Some(true)` prefers test segments, `Some(false)` implementation segments.
    pub prefer_tests: Option<bool>,
}

#[derive(Clone)]
pub struct HitDoc {
    pub repo: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub lang: String,
    pub symbol: Option<String>,
    pub snippet: String,
    pub score: f32,
    pub is_test: bool,
    /// Exact-case definition match; ordered before case-folded matches.
    exact: bool,
}

pub struct SearchResult {
    pub docs: Vec<HitDoc>,
    /// Offline evaluation only: candidates before final reranking/output budgeting. For words
    /// this is the raw top-80 pool before duplicate collapse, test preference and same-file
    /// postponement; for other modes it is the sorted/verified candidate list.
    #[cfg(feature = "search-eval")]
    pub pre_rerank: Vec<HitDoc>,
    /// The strict query had zero hits and glossary concepts were executed instead.
    pub glossary_only: bool,
    /// Literal candidates had at least one more document than could be verified.
    pub literal_truncated: bool,
    /// Literal candidates actually inspected by verbatim verification.
    pub literal_verified: usize,
}

impl SearchResult {
    fn plain(
        docs: Vec<HitDoc>,
        glossary_only: bool,
        literal_truncated: bool,
        literal_verified: usize,
    ) -> SearchResult {
        SearchResult {
            docs,
            #[cfg(feature = "search-eval")]
            pre_rerank: Vec::new(),
            glossary_only,
            literal_truncated,
            literal_verified,
        }
    }

    #[cfg(feature = "search-eval")]
    fn observed_docs(mut self, observe: bool) -> SearchResult {
        if observe {
            self.pre_rerank = self.docs.clone();
        }
        self
    }

    #[cfg(feature = "search-eval")]
    fn observed_pool(mut self, pool: Vec<HitDoc>) -> SearchResult {
        self.pre_rerank = pool;
        self
    }
}

#[cfg(feature = "search-eval")]
impl Stats {
    pub fn files(&self) -> u64 {
        self.files
    }

    pub fn segments(&self) -> u64 {
        self.segments
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn syntax_fallback_files(&self) -> u64 {
        self.syntax_fallback
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    #[serde(default)]
    files: u64,
    #[serde(default)]
    segments: u64,
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    skipped: BTreeMap<String, u64>,
    #[serde(default)]
    syntax_fallback: u64,
}

impl Stats {
    fn skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_owned()).or_default() += 1;
    }

    fn unskip(&mut self, reason: &str) {
        let Some(n) = self.skipped.get_mut(reason) else {
            return;
        };
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.skipped.remove(reason);
        }
    }

    fn unskip_many(&mut self, reason: &str, count: u64) {
        let Some(n) = self.skipped.get_mut(reason) else {
            return;
        };
        *n = n.saturating_sub(count);
        if *n == 0 {
            self.skipped.remove(reason);
        }
    }

    fn add_file(&mut self, bytes: usize, segments: usize, syntax_fallback: bool) {
        self.files += 1;
        self.bytes += bytes as u64;
        self.segments += segments as u64;
        if syntax_fallback {
            self.syntax_fallback += 1;
        }
    }

    fn remove_file(&mut self, bytes: usize, segments: usize, syntax_fallback: bool) {
        self.files = self.files.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes as u64);
        self.segments = self.segments.saturating_sub(segments as u64);
        if syntax_fallback {
            self.syntax_fallback = self.syntax_fallback.saturating_sub(1);
        }
    }

    fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }
}

#[derive(Clone, Copy)]
struct FileEntry {
    oid: ObjectId,
    mode: gix::objs::tree::EntryMode,
}

#[derive(Default)]
struct TreeFiles {
    files: BTreeMap<String, FileEntry>,
    unreadable_paths: u64,
}

struct Planned {
    /// Whole-repo term deletion (baseline missing or rules changed) instead of keyed file deletion.
    full: bool,
    delete_keys: Vec<String>,
    segments: Vec<text::Segment>,
    stats: Stats,
}

impl Engine {
    /// Opens an existing index without mutating it. A persisted schema that lacks current fields
    /// is reported as [`OpenExisting::Incompatible`] so the caller can rebuild side by side.
    pub fn open_existing(root: &Path, limits: WriterLimits) -> Result<OpenExisting, String> {
        if !root.join("meta.json").exists() {
            return Ok(OpenExisting::Missing);
        }
        let index = Index::open_in_dir(root).map_err(|e| e.to_string())?;
        let schema = index.schema();
        let Ok(f) = Fields::new(&schema) else {
            return Ok(OpenExisting::Incompatible);
        };
        // A prior commit/reload may have failed after writing new segment files but before
        // meta.json advanced. Those files are not referenced by the committed view; remove them
        // so a retry does not collide with stale names (e.g. `<segment>.<opstamp>.del`).
        clean_orphan_segment_files(root, &index);
        let rules = text::rules(f.tri.is_some());
        let writer = new_writer(&index, limits)?;
        let reader = reader_for(&index)?;
        Ok(OpenExisting::Ready(Box::new(Engine {
            writer,
            reader,
            f,
            rules,
            unsettled: false,
        })))
    }

    /// Creates a fresh index in an empty/nonexistent directory.
    pub fn create_at(root: &Path, limits: WriterLimits, trigrams: bool) -> Result<Engine, String> {
        recreate_dir(root)?;
        let schema = build_schema(trigrams);
        let index = Index::create_in_dir(root, schema.clone()).map_err(|e| e.to_string())?;
        let f = Fields::new(&schema)?;
        let rules = text::rules(trigrams);
        let writer = new_writer(&index, limits)?;
        let reader = reader_for(&index)?;
        Ok(Engine {
            writer,
            reader,
            f,
            rules,
            unsettled: false,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            searcher: self.reader.searcher(),
            f: self.f,
        }
    }

    pub fn is_unsettled(&self) -> bool {
        self.unsettled
    }

    /// Whether this writer's schema stores the optional `tri` field.
    pub fn has_trigrams(&self) -> bool {
        self.f.tri.is_some()
    }

    /// Current repo state read from the reader's committed view.
    pub fn state_now(&self, repo: &str) -> Result<Option<RepoState>, String> {
        self.snapshot().state(repo)
    }

    /// Canonical URLs that currently have a repo state marker in the committed view.
    pub fn indexed_repos(&self) -> Result<Vec<String>, String> {
        Ok(self.snapshot().repo_states()?.into_keys().collect())
    }

    /// Repo state markers in the committed view, keyed by canonical URL.
    pub fn repo_states(&self) -> Result<BTreeMap<String, RepoState>, String> {
        self.snapshot().repo_states()
    }

    /// Replaces every chunk and the state marker of `url` from one pinned commit (the missing
    /// baseline / rule-change recovery path), then commits and reloads before it is searchable.
    pub fn replace_repo(
        &mut self,
        url: &str,
        path: &Path,
        commit_id: ObjectId,
    ) -> Result<(), String> {
        let repo = open_repo(path)?;
        let tree = repo
            .find_commit(commit_id)
            .map_err(|e| format!("commit {commit_id}: {e}"))?
            .tree()
            .map_err(|e| e.to_string())?;
        let target = list_tree_files(&tree)?;
        let plan = full_plan(&repo, &target)?;
        self.write_plan(url, commit_id, plan)
    }

    /// Publishes the target commit incrementally from the last published commit, replacing only
    /// files whose path, mode or blob changed. Falls back to whole-repo replacement when the
    /// published baseline is absent or unreadable.
    pub fn update_repo(
        &mut self,
        url: &str,
        path: &Path,
        commit_id: ObjectId,
    ) -> Result<bool, String> {
        let repo = open_repo(path)?;
        let current = self.state_now(url)?;
        let target_s = commit_id.to_string();
        if let Some(st) = &current {
            if st.rules == self.rules && st.commit == target_s {
                return Ok(false);
            }
        }
        let base = current
            .as_ref()
            .filter(|st| st.rules == self.rules)
            .and_then(|st| {
                repo.rev_parse_single(st.commit.as_str())
                    .ok()?
                    .object()
                    .ok()?
                    .peel_to_commit()
                    .ok()
                    .map(|c| c.id)
            });
        let target_commit = repo
            .find_commit(commit_id)
            .map_err(|e| format!("commit {commit_id}: {e}"))?;
        let target_tree = target_commit.tree().map_err(|e| e.to_string())?;
        let target_files = list_tree_files(&target_tree)?;
        if let (Some(st), Some(base_commit)) = (&current, base) {
            if let Ok(base_tree) = repo.find_commit(base_commit).and_then(|c| c.tree()) {
                if let Ok(base_files) = list_tree_files(&base_tree) {
                    if let Some(plan) =
                        incremental_plan(&repo, url, &base_files, &target_files, st.stats.clone())?
                    {
                        self.write_plan(url, commit_id, plan)?;
                        return Ok(true);
                    }
                }
            }
        }
        self.replace_repo(url, path, commit_id)?;
        Ok(true)
    }

    /// Deletes a repository's marker and every chunk. Does nothing when no marker exists.
    pub fn delete_repo(&mut self, url: &str) -> Result<bool, String> {
        if self.state_now(url)?.is_none() {
            return Ok(false);
        }
        self.writer
            .delete_term(Term::from_field_text(self.f.repo, url));
        commit_and_reload(&mut self.writer, &mut self.reader, &mut self.unsettled)?;
        Ok(true)
    }

    fn write_plan(&mut self, url: &str, commit_id: ObjectId, plan: Planned) -> Result<(), String> {
        let result = (|| -> Result<(), String> {
            if plan.full {
                self.writer
                    .delete_term(Term::from_field_text(self.f.repo, url));
            } else {
                self.writer
                    .delete_term(Term::from_field_text(self.f.file_key, &repo_key(url)));
                for key in &plan.delete_keys {
                    self.writer
                        .delete_term(Term::from_field_text(self.f.file_key, key));
                }
            }
            for seg in &plan.segments {
                self.add_segment_doc(url, seg)?;
            }
            self.add_state_doc(url, commit_id, &plan.stats)?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = self.writer.rollback();
            return Err(e);
        }
        match self.writer.commit() {
            Ok(_) => {}
            Err(e) => {
                let _ = self.writer.rollback();
                self.unsettled = true;
                return Err(format!("commit search index: {e}"));
            }
        }
        if let Err(e) = self.reader.reload() {
            self.unsettled = true;
            return Err(format!("reload search reader: {e}"));
        }
        Ok(())
    }

    fn add_segment_doc(&mut self, url: &str, seg: &text::Segment) -> Result<(), String> {
        let mut doc = TantivyDocument::new();
        doc.add_text(self.f.kind, "chunk");
        doc.add_text(self.f.repo, url);
        doc.add_text(self.f.path, &seg.path);
        doc.add_text(self.f.file_key, file_key(url, &seg.path));
        doc.add_text(self.f.lang, seg.lang);
        for token in &seg.tokens {
            doc.add_text(self.f.tokens, token);
        }
        for prefix in text::path_prefix_terms(&seg.path) {
            doc.add_text(self.f.path_prefixes, prefix);
        }
        doc.add_u64(self.f.start_line, seg.start_line as u64);
        doc.add_u64(self.f.end_line, seg.end_line as u64);
        doc.add_text(self.f.snippet, &seg.snippet);
        doc.add_text(self.f.blob_oid, &seg.blob_oid);
        doc.add_u64(self.f.is_test, seg.is_test as u64);
        doc.add_u64(self.f.is_definition, seg.is_definition as u64);
        if let Some(symbol) = &seg.symbol {
            doc.add_text(self.f.symbol, symbol);
            doc.add_text(self.f.symbol_folded, symbol.to_lowercase());
            doc.add_text(self.f.name_words, text::words_index_text(symbol));
        }
        doc.add_text(self.f.body_words, text::words_index_text(&seg.snippet));
        if let Some(tri) = self.f.tri {
            for gram in text::trigrams(&seg.snippet) {
                doc.add_text(tri, &gram);
            }
        }
        doc.add_text(self.f.path_words, text::words_index_text(&seg.path));
        if let Some(owner) = &seg.owner {
            if !owner.is_empty() {
                doc.add_text(self.f.owner, owner);
                doc.add_text(self.f.owner_folded, owner.to_lowercase());
            }
        }
        if let Some(text) = &seg.doc {
            doc.add_text(self.f.doc, text);
            doc.add_text(self.f.doc_words, text::words_index_text(text));
        }
        self.writer
            .add_document(doc)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn add_state_doc(
        &mut self,
        url: &str,
        commit_id: ObjectId,
        stats: &Stats,
    ) -> Result<(), String> {
        // The marker is committed in the same transaction as the chunks.
        let mut state = TantivyDocument::new();
        state.add_text(self.f.kind, "state");
        state.add_text(self.f.repo, url);
        state.add_text(self.f.file_key, repo_key(url));
        state.add_text(self.f.commit, commit_id.to_string());
        state.add_text(self.f.rules, self.rules);
        state.add_text(self.f.stats, stats.json());
        self.writer
            .add_document(state)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn new_writer(index: &Index, limits: WriterLimits) -> Result<IndexWriter, String> {
    let threads = limits.threads.max(1);
    let memory = limits.memory as usize;
    // A child process forked while a writer was open can briefly inherit its file descriptor
    // (CLOEXEC closes it only at exec) and keep the writer flock busy. Retry briefly before
    // reporting the lock as held by another writer.
    let mut retries = 0;
    loop {
        match index.writer_with_num_threads(threads, memory) {
            Ok(writer) => return Ok(writer),
            Err(tantivy::TantivyError::LockFailure(..)) if retries < 50 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn reader_for(index: &Index) -> Result<IndexReader, String> {
    index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(|e| format!("search reader: {e}"))
}

/// Opens a read-only snapshot of an existing index without touching its writer lock. Used to
/// keep serving the old directory while a replacement is built.
pub fn snapshot_existing(root: &Path) -> Result<Option<Snapshot>, String> {
    if !root.join("meta.json").exists() {
        return Ok(None);
    }
    let index = Index::open_in_dir(root).map_err(|e| e.to_string())?;
    let schema = index.schema();
    let Ok(f) = Fields::new(&schema) else {
        return Ok(None);
    };
    let reader = reader_for(&index)?;
    Ok(Some(Snapshot {
        searcher: reader.searcher(),
        f,
    }))
}

fn clean_orphan_segment_files(root: &Path, index: &Index) {
    let Ok(metas) = index.searchable_segment_metas() else {
        return;
    };
    let living: BTreeSet<String> = metas.iter().map(|m| m.id().uuid_string()).collect();
    let living_deletes: BTreeSet<String> = metas
        .iter()
        .map(|m| {
            m.relative_path(tantivy::index::SegmentComponent::Delete)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = name.as_bytes();
        if bytes.len() <= 32 || bytes[32] != b'.' {
            continue;
        }
        let prefix = &name[..32];
        if !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let orphan =
            !living.contains(prefix) || (name.ends_with(".del") && !living_deletes.contains(&name));
        if orphan {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn recreate_dir(root: &Path) -> Result<(), String> {
    if root.exists() {
        std::fs::remove_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    }
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))
}

/// Verifies one persisted chunk against the Git blob at the marker commit: the blob OID must
/// match and the stored snippet must equal those exact source lines.
pub fn verify_sample(repo_path: &Path, commit: &str, chunk: &SampleChunk) -> Result<(), String> {
    let repo = open_repo(repo_path)?;
    let rev = format!("{commit}:{}", chunk.path);
    let id = repo
        .rev_parse_single(rev.as_str())
        .map_err(|e| format!("sample {rev}: {e}"))?;
    let actual = id.detach();
    let expected = gix::ObjectId::from_hex(chunk.blob_oid.as_bytes())
        .map_err(|e| format!("sample {} blob id: {e}", chunk.path))?;
    if actual != expected {
        return Err(format!(
            "sample {} blob mismatch: index {} != git {actual}",
            chunk.path, chunk.blob_oid
        ));
    }
    let object = repo.find_object(actual).map_err(|e| e.to_string())?;
    let text = std::str::from_utf8(&object.data)
        .map_err(|_| format!("sample {} is not UTF-8", chunk.path))?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (start, end) = (chunk.start_line as usize, chunk.end_line as usize);
    if start == 0 || end < start || end > lines.len() {
        return Err(format!(
            "sample {} lines {start}..{end} outside {} lines",
            chunk.path,
            lines.len()
        ));
    }
    let expected: String = lines[start - 1..end].concat();
    if expected != chunk.snippet {
        return Err(format!(
            "sample {} lines {start}..{end} do not match stored snippet",
            chunk.path
        ));
    }
    Ok(())
}

fn open_repo(path: &Path) -> Result<gix::Repository, String> {
    gix::open_opts(path, gix::open::Options::isolated())
        .map_err(|e| format!("open {}: {e}", path.display()))
}

fn list_tree_files(tree: &gix::Tree<'_>) -> Result<TreeFiles, String> {
    let mut rec = gix::traverse::tree::Recorder::default();
    tree.traverse()
        .breadthfirst(&mut rec)
        .map_err(|e| e.to_string())?;
    let mut out = TreeFiles::default();
    for e in rec.records {
        if e.mode.is_tree() {
            continue;
        }
        match std::str::from_utf8(e.filepath.as_ref()) {
            Ok(path) => {
                out.files.insert(
                    path.to_owned(),
                    FileEntry {
                        oid: e.oid,
                        mode: e.mode,
                    },
                );
            }
            Err(_) => out.unreadable_paths += 1,
        }
    }
    Ok(out)
}

fn full_plan(repo: &gix::Repository, target: &TreeFiles) -> Result<Planned, String> {
    let mut stats = Stats::default();
    for _ in 0..target.unreadable_paths {
        stats.skip(text::Skip::UnreadablePath.as_str());
    }
    let mut segments = Vec::new();
    for (path, entry) in &target.files {
        add_target_file(repo, path, entry, &mut stats, &mut segments)?;
    }
    Ok(Planned {
        full: true,
        delete_keys: Vec::new(),
        segments,
        stats,
    })
}

/// Returns `Ok(None)` when the published baseline cannot supply old stats, asking the caller to
/// fall back to a whole-repo rebuild. Target read errors are returned as `Err`.
fn incremental_plan(
    repo: &gix::Repository,
    url: &str,
    base: &TreeFiles,
    target: &TreeFiles,
    mut stats: Stats,
) -> Result<Option<Planned>, String> {
    let mut delete_keys = Vec::new();
    let mut segments = Vec::new();
    let paths: BTreeSet<&String> = base.files.keys().chain(target.files.keys()).collect();
    for path in paths {
        let old = base.files.get(path);
        let new = target.files.get(path);
        if let (Some(a), Some(b)) = (old, new) {
            if a.oid == b.oid && a.mode == b.mode {
                continue;
            }
        }
        delete_keys.push(file_key(url, path));
        if let Some(entry) = old {
            if !remove_old_file(repo, path, entry, &mut stats)? {
                return Ok(None);
            }
        }
        if let Some(entry) = new {
            add_target_file(repo, path, entry, &mut stats, &mut segments)?;
        }
    }
    // Non-UTF-8 paths are not keyed, so reconcile their aggregate skip count directly.
    if base.unreadable_paths > 0 {
        stats.unskip_many(text::Skip::UnreadablePath.as_str(), base.unreadable_paths);
    }
    for _ in 0..target.unreadable_paths {
        stats.skip(text::Skip::UnreadablePath.as_str());
    }
    Ok(Some(Planned {
        full: false,
        delete_keys,
        segments,
        stats,
    }))
}

/// Removes one old file's contribution from the aggregate stats. Returns `Ok(false)` when the
/// baseline blob cannot be read (so the caller rebuilds the whole repo).
fn remove_old_file(
    repo: &gix::Repository,
    path: &str,
    entry: &FileEntry,
    stats: &mut Stats,
) -> Result<bool, String> {
    if !entry.mode.is_blob() {
        stats.unskip("not_regular");
        return Ok(true);
    }
    let Ok(obj) = repo.find_object(entry.oid) else {
        return Ok(false);
    };
    match text::segments(path, &entry.oid.to_string(), &obj.data) {
        Ok(file) => {
            stats.remove_file(obj.data.len(), file.segments.len(), file.syntax_fallback);
            Ok(true)
        }
        Err(reason) => {
            stats.unskip(reason.as_str());
            Ok(true)
        }
    }
}

fn add_target_file(
    repo: &gix::Repository,
    path: &str,
    entry: &FileEntry,
    stats: &mut Stats,
    segments: &mut Vec<text::Segment>,
) -> Result<(), String> {
    if !entry.mode.is_blob() {
        stats.skip("not_regular");
        return Ok(());
    }
    let obj = repo
        .find_object(entry.oid)
        .map_err(|e| format!("blob {}: {e}", entry.oid))?;
    match text::segments(path, &entry.oid.to_string(), &obj.data) {
        Ok(mut file) => {
            stats.add_file(obj.data.len(), file.segments.len(), file.syntax_fallback);
            segments.append(&mut file.segments);
        }
        Err(reason) => stats.skip(reason.as_str()),
    }
    Ok(())
}

fn commit_and_reload(
    writer: &mut IndexWriter,
    reader: &mut IndexReader,
    unsettled: &mut bool,
) -> Result<(), String> {
    match writer.commit() {
        Ok(_) => {}
        Err(e) => {
            let _ = writer.rollback();
            *unsettled = true;
            return Err(format!("commit search index: {e}"));
        }
    }
    if let Err(e) = reader.reload() {
        *unsettled = true;
        return Err(format!("reload search reader: {e}"));
    }
    Ok(())
}

impl Snapshot {
    /// Whether the serving schema stores the optional case-sensitive `tri` field.
    pub fn has_trigrams(&self) -> bool {
        self.f.tri.is_some()
    }

    /// Every repo state marker in this reader view.
    pub fn repo_states(&self) -> Result<BTreeMap<String, RepoState>, String> {
        let q = TermQuery::new(
            Term::from_field_text(self.f.kind, "state"),
            IndexRecordOption::Basic,
        );
        let docs = self
            .searcher
            .search(&q, &DocSetCollector)
            .map_err(|e| e.to_string())?;
        let mut out = BTreeMap::new();
        for addr in docs {
            let doc: TantivyDocument = self.searcher.doc(addr).map_err(|e| e.to_string())?;
            let Some(repo) = text_of(&doc, self.f.repo) else {
                continue;
            };
            let stats = text_of(&doc, self.f.stats)
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            out.insert(
                repo,
                RepoState {
                    commit: text_of(&doc, self.f.commit).unwrap_or_default(),
                    rules: text_of(&doc, self.f.rules).unwrap_or_default(),
                    stats,
                },
            );
        }
        Ok(out)
    }

    /// Repo markers plus aggregated exclusion reasons from this reader view.
    pub fn summary(&self) -> Result<IndexSummary, String> {
        let repo_states = self.repo_states()?;
        let mut skipped = BTreeMap::new();
        for st in repo_states.values() {
            for (reason, count) in &st.stats.skipped {
                *skipped.entry(reason.clone()).or_default() += count;
            }
        }
        Ok(IndexSummary {
            repo_states,
            skipped,
        })
    }

    /// At most `limit` chunk documents for pre-switch sample read-back.
    pub fn sample_chunks(&self, limit: usize) -> Result<Vec<SampleChunk>, String> {
        let q = TermQuery::new(
            Term::from_field_text(self.f.kind, "chunk"),
            IndexRecordOption::Basic,
        );
        let docs = self
            .searcher
            .search(&q, &DocSetCollector)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for addr in docs.into_iter().take(limit) {
            let doc: TantivyDocument = self.searcher.doc(addr).map_err(|e| e.to_string())?;
            out.push(SampleChunk {
                repo: text_of(&doc, self.f.repo).unwrap_or_default(),
                path: text_of(&doc, self.f.path).unwrap_or_default(),
                blob_oid: text_of(&doc, self.f.blob_oid).unwrap_or_default(),
                start_line: doc
                    .get_first(self.f.start_line)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32,
                end_line: doc
                    .get_first(self.f.end_line)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32,
                snippet: text_of(&doc, self.f.snippet).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    pub fn state(&self, repo: &str) -> Result<Option<RepoState>, String> {
        let q = BooleanQuery::new(vec![
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.kind, "state"),
                    IndexRecordOption::Basic,
                )),
            ),
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.repo, repo),
                    IndexRecordOption::Basic,
                )),
            ),
        ]);
        let top = self
            .searcher
            .search(&q, &TopDocs::with_limit(1).order_by_score())
            .map_err(|e| e.to_string())?;
        let Some((_, addr)) = top.first() else {
            return Ok(None);
        };
        let doc: TantivyDocument = self.searcher.doc(*addr).map_err(|e| e.to_string())?;
        let stats = text_of(&doc, self.f.stats)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(Some(RepoState {
            commit: text_of(&doc, self.f.commit).unwrap_or_default(),
            rules: text_of(&doc, self.f.rules).unwrap_or_default(),
            stats,
        }))
    }

    fn base_filter(&self, input: &QueryInput) -> Vec<(Occur, Box<dyn Query>)> {
        let repo_terms: Vec<Term> = input
            .repos
            .iter()
            .map(|r| Term::from_field_text(self.f.repo, r))
            .collect();
        let mut subs: Vec<(Occur, Box<dyn Query>)> = vec![
            (Occur::Must, Box::new(TermSetQuery::new(repo_terms))),
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.kind, "chunk"),
                    IndexRecordOption::Basic,
                )),
            ),
        ];
        if let Some(lang) = &input.lang {
            subs.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.lang, lang),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        if let Some(prefix) = &input.path_prefix {
            subs.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.path_prefixes, prefix),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        subs
    }

    fn basic_query(&self, input: &QueryInput) -> Option<Box<dyn Query>> {
        let mut subs = self.base_filter(input);
        match &input.matcher {
            QueryMatcher::Token { tokens } => {
                if tokens.is_empty() {
                    return None;
                }
                for token in tokens {
                    subs.push((
                        Occur::Must,
                        Box::new(TermQuery::new(
                            Term::from_field_text(self.f.tokens, token),
                            IndexRecordOption::Basic,
                        )),
                    ));
                }
            }
            QueryMatcher::Definition(q) => {
                if q.name_exact.is_empty() {
                    return None;
                }
                subs.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_u64(self.f.is_definition, 1),
                        IndexRecordOption::Basic,
                    )),
                ));
                subs.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.f.symbol_folded, &q.name_folded),
                        IndexRecordOption::Basic,
                    )),
                ));
                if let Some(owner_folded) = &q.owner_folded {
                    subs.push((
                        Occur::Must,
                        Box::new(TermQuery::new(
                            Term::from_field_text(self.f.owner_folded, owner_folded),
                            IndexRecordOption::Basic,
                        )),
                    ));
                }
                // Exact-case terms are optional boosts, so folded matches still run; the
                // post-sort below puts exact matches first deterministically.
                subs.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(TermQuery::new(
                            Term::from_field_text(self.f.symbol, &q.name_exact),
                            IndexRecordOption::Basic,
                        )),
                        10.0,
                    )),
                ));
                if let Some(owner_exact) = &q.owner_exact {
                    subs.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(
                            Box::new(TermQuery::new(
                                Term::from_field_text(self.f.owner, owner_exact),
                                IndexRecordOption::Basic,
                            )),
                            10.0,
                        )),
                    ));
                }
            }
            QueryMatcher::Words(_) | QueryMatcher::Literal(_) => return None,
        }
        Some(Box::new(BooleanQuery::new(subs)))
    }

    fn literal_boost_clauses(&self, subs: &mut Vec<(Occur, Box<dyn Query>)>, q: &LiteralQuery) {
        for term in &q.boost {
            subs.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.f.tokens, term),
                        IndexRecordOption::Basic,
                    )),
                    LITERAL_BOUNDARY_BOOST,
                )),
            ));
        }
    }

    fn literal_word_query(&self, input: &QueryInput, q: &LiteralQuery) -> Option<Box<dyn Query>> {
        if q.required.is_empty() {
            return None;
        }
        let mut subs = self.base_filter(input);
        for term in &q.required {
            subs.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.tokens, term),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        self.literal_boost_clauses(&mut subs, q);
        Some(Box::new(BooleanQuery::new(subs)))
    }

    /// Trigrams replace the word prefilter when the serving schema has `tri`: sample up to 16
    /// query windows, then require the up-to-5 rarest terms from the same Searcher. Boundary
    /// words remain optional score boosts only.
    fn literal_trigram_query(
        &self,
        input: &QueryInput,
        q: &LiteralQuery,
    ) -> Result<Option<Box<dyn Query>>, String> {
        let Some(tri) = self.f.tri else {
            return Ok(None);
        };
        let windows = text::query_trigrams(&q.text);
        if windows.is_empty() {
            return Ok(None);
        }
        let mut ranked = Vec::with_capacity(windows.len());
        for gram in windows {
            let term = Term::from_field_text(tri, &gram);
            let freq = self.searcher.doc_freq(&term).map_err(|e| e.to_string())?;
            ranked.push((freq, gram));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        ranked.truncate(5);
        let mut subs = self.base_filter(input);
        for (_, gram) in ranked {
            subs.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(tri, &gram),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        self.literal_boost_clauses(&mut subs, q);
        Ok(Some(Box::new(BooleanQuery::new(subs))))
    }

    fn literal_query(
        &self,
        input: &QueryInput,
        q: &LiteralQuery,
    ) -> Result<Option<Box<dyn Query>>, String> {
        if self.f.tri.is_some() && q.text.chars().count() >= 3 {
            self.literal_trigram_query(input, q)
        } else {
            Ok(self.literal_word_query(input, q))
        }
    }

    /// Fetches one extra candidate to detect truncation, verifies at most the base pool size
    /// against the exact case-sensitive query text, and reports whether an extra candidate
    /// existed. Shared by every literal prefilter (including future trigram support).
    fn search_literal(
        &self,
        input: &QueryInput,
        q: &LiteralQuery,
        #[cfg(feature = "search-eval")] observe: bool,
    ) -> Result<SearchResult, String> {
        let Some(query) = self.literal_query(input, q)? else {
            return Ok(SearchResult::plain(Vec::new(), false, false, 0));
        };
        let limit = gitfar_proto::SEARCH_CANDIDATE_POOL + 1;
        let top = self
            .searcher
            .search(query.as_ref(), &TopDocs::with_limit(limit).order_by_score())
            .map_err(|e| e.to_string())?;
        let mut hits = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: TantivyDocument = self.searcher.doc(addr).map_err(|e| e.to_string())?;
            let is_test = doc.get_first(self.f.is_test).and_then(|v| v.as_u64()) == Some(1);
            let score = match input.prefer_tests {
                Some(prefer) if is_test == prefer => score + 100.0,
                _ => score,
            };
            let start_line = doc
                .get_first(self.f.start_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let end_line = doc
                .get_first(self.f.end_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            hits.push(HitDoc {
                repo: text_of(&doc, self.f.repo).unwrap_or_default(),
                path: text_of(&doc, self.f.path).unwrap_or_default(),
                start_line,
                end_line,
                lang: text_of(&doc, self.f.lang).unwrap_or_default(),
                symbol: None,
                snippet: text_of(&doc, self.f.snippet).unwrap_or_default(),
                score,
                is_test,
                exact: false,
            });
        }
        hits.sort_by(|a, b| {
            let by_score = if (b.score - a.score).abs() <= 1e-6 {
                Ordering::Equal
            } else {
                b.score.total_cmp(&a.score)
            };
            by_score
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        let literal_truncated = hits.len() > gitfar_proto::SEARCH_CANDIDATE_POOL;
        let literal_verified = hits.len().min(gitfar_proto::SEARCH_CANDIDATE_POOL);
        let docs: Vec<HitDoc> = hits
            .into_iter()
            .take(gitfar_proto::SEARCH_CANDIDATE_POOL)
            .filter(|d| d.snippet.contains(&q.text))
            .collect();
        let out = SearchResult::plain(docs, false, literal_truncated, literal_verified);
        #[cfg(feature = "search-eval")]
        let out = out.observed_docs(observe);
        Ok(out)
    }

    fn words_query(
        &self,
        input: &QueryInput,
        concepts: &[Vec<String>],
        phrase: Option<&[String]>,
    ) -> Option<Box<dyn Query>> {
        if concepts.is_empty() {
            return None;
        }
        let mut clauses = self.base_filter(input);
        let mut concept_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for terms in concepts {
            let mut disjuncts: Vec<Box<dyn Query>> = Vec::new();
            for term in terms {
                for (field, weight) in [
                    (self.f.name_words, NAME_WEIGHT),
                    (self.f.doc_words, DOC_WEIGHT),
                    (self.f.body_words, BODY_WEIGHT),
                    (self.f.path_words, PATH_WEIGHT),
                ] {
                    let tq = TermQuery::new(
                        Term::from_field_text(field, term),
                        IndexRecordOption::WithFreqs,
                    );
                    disjuncts.push(Box::new(BoostQuery::new(Box::new(tq), weight)));
                }
            }
            if !disjuncts.is_empty() {
                concept_clauses.push((
                    Occur::Should,
                    Box::new(DisjunctionMaxQuery::with_tie_breaker(
                        disjuncts,
                        DISMAX_TIE_BREAKER,
                    )),
                ));
            }
        }
        let n = concept_clauses.len();
        if n == 0 {
            return None;
        }
        let required = if n <= 2 { n } else { (2 * n).div_ceil(3) };
        clauses.push((
            Occur::Must,
            Box::new(BooleanQuery::with_minimum_required_clauses(
                concept_clauses,
                required,
            )),
        ));
        // Phrase and filters are optional boost/filters, never concept-count substitutes.
        if let Some(phrase) = phrase {
            if (2..=5).contains(&phrase.len()) {
                let terms: Vec<Term> = phrase
                    .iter()
                    .map(|t| Term::from_field_text(self.f.name_words, t))
                    .collect();
                clauses.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(PhraseQuery::new(terms)),
                        PHRASE_BOOST,
                    )),
                ));
            }
        }
        Some(Box::new(BooleanQuery::new(clauses)))
    }

    #[cfg(feature = "search-eval")]
    fn search_words(
        &self,
        input: &QueryInput,
        concepts: &[Vec<String>],
        phrase: Option<&[String]>,
        observe: bool,
    ) -> Result<(Vec<HitDoc>, Vec<HitDoc>), String> {
        let raw = self.search_words_pool(input, concepts, phrase)?;
        if observe {
            let reranked = self.rerank_words(raw.clone(), input.prefer_tests);
            Ok((raw, reranked))
        } else {
            let reranked = self.rerank_words(raw, input.prefer_tests);
            Ok((Vec::new(), reranked))
        }
    }

    #[cfg(not(feature = "search-eval"))]
    fn search_words(
        &self,
        input: &QueryInput,
        concepts: &[Vec<String>],
        phrase: Option<&[String]>,
    ) -> Result<Vec<HitDoc>, String> {
        let raw = self.search_words_pool(input, concepts, phrase)?;
        Ok(self.rerank_words(raw, input.prefer_tests))
    }

    fn search_words_pool(
        &self,
        input: &QueryInput,
        concepts: &[Vec<String>],
        phrase: Option<&[String]>,
    ) -> Result<Vec<HitDoc>, String> {
        let Some(q) = self.words_query(input, concepts, phrase) else {
            return Ok(Vec::new());
        };
        let top = self
            .searcher
            .search(
                q.as_ref(),
                &TopDocs::with_limit(gitfar_proto::SEARCH_CANDIDATE_POOL).order_by_score(),
            )
            .map_err(|e| e.to_string())?;
        let mut hits = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: TantivyDocument = self.searcher.doc(addr).map_err(|e| e.to_string())?;
            let is_test = doc.get_first(self.f.is_test).and_then(|v| v.as_u64()) == Some(1);
            let start_line = doc
                .get_first(self.f.start_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let end_line = doc
                .get_first(self.f.end_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            hits.push(HitDoc {
                repo: text_of(&doc, self.f.repo).unwrap_or_default(),
                path: text_of(&doc, self.f.path).unwrap_or_default(),
                start_line,
                end_line,
                lang: text_of(&doc, self.f.lang).unwrap_or_default(),
                symbol: text_of(&doc, self.f.symbol),
                snippet: text_of(&doc, self.f.snippet).unwrap_or_default(),
                score,
                is_test,
                exact: false,
            });
        }
        Ok(hits)
    }

    /// Reranks already-authorized candidates: same-repo identical bodies collapse, tests carry
    /// the preference multiplier, and later segments of one file are moderately postponed.
    fn rerank_words(&self, docs: Vec<HitDoc>, prefer_tests: Option<bool>) -> Vec<HitDoc> {
        let mut seen = std::collections::HashSet::new();
        let mut docs: Vec<HitDoc> = docs
            .into_iter()
            .filter(|d| seen.insert((d.repo.clone(), d.snippet.clone())))
            .collect();
        let prefer_tests = prefer_tests.unwrap_or(false);
        for d in &mut docs {
            if prefer_tests {
                if d.is_test {
                    d.score *= PREFER_TESTS_TEST_FACTOR;
                }
            } else if d.is_test {
                d.score *= PREFER_IMPLEMENTATION_TEST_FACTOR;
            }
        }
        let mut file_counts: BTreeMap<(String, String), i32> = BTreeMap::new();
        let mut out = Vec::with_capacity(docs.len());
        while !docs.is_empty() {
            let mut best = 0usize;
            let mut best_score = f32::NEG_INFINITY;
            for (i, d) in docs.iter().enumerate() {
                let seen_in_file = file_counts
                    .get(&(d.repo.clone(), d.path.clone()))
                    .copied()
                    .unwrap_or(0);
                let adjusted = d.score * SAME_FILE_FACTOR.powi(seen_in_file);
                let better = if i == 0 {
                    true
                } else if (adjusted - best_score).abs() <= 1e-6 {
                    (d.repo.as_str(), d.path.as_str(), d.start_line)
                        < (
                            docs[best].repo.as_str(),
                            docs[best].path.as_str(),
                            docs[best].start_line,
                        )
                } else {
                    adjusted > best_score
                };
                if better {
                    best = i;
                    best_score = adjusted;
                }
            }
            let d = docs.remove(best);
            *file_counts
                .entry((d.repo.clone(), d.path.clone()))
                .or_default() += 1;
            out.push(d);
        }
        out
    }

    /// One Searcher serves filtering, matching and hit metadata for the whole query.
    pub fn search(&self, input: &QueryInput) -> Result<SearchResult, String> {
        self.search_inner(
            input,
            #[cfg(feature = "search-eval")]
            false,
        )
    }

    /// Offline evaluation variant of [`Snapshot::search`] that also retains the pre-rerank
    /// candidate pool. Production queries call [`Snapshot::search`] and pay no extra clones.
    #[cfg(feature = "search-eval")]
    pub fn search_observed(&self, input: &QueryInput) -> Result<SearchResult, String> {
        self.search_inner(input, true)
    }

    fn search_inner(
        &self,
        input: &QueryInput,
        #[cfg(feature = "search-eval")] observe: bool,
    ) -> Result<SearchResult, String> {
        if input.repos.is_empty() {
            return Ok(SearchResult::plain(Vec::new(), false, false, 0));
        }
        if let QueryMatcher::Literal(q) = &input.matcher {
            return self.search_literal(
                input,
                q,
                #[cfg(feature = "search-eval")]
                observe,
            );
        }
        if let QueryMatcher::Words(w) = &input.matcher {
            #[cfg(feature = "search-eval")]
            let (strict_pool, strict) =
                self.search_words(input, &w.concepts, w.phrase.as_deref(), observe)?;
            #[cfg(not(feature = "search-eval"))]
            let strict = self.search_words(input, &w.concepts, w.phrase.as_deref())?;
            if !strict.is_empty() {
                let out = SearchResult::plain(strict, false, false, 0);
                #[cfg(feature = "search-eval")]
                let out = out.observed_pool(strict_pool);
                return Ok(out);
            }
            if w.glossary_concepts.is_empty() {
                return Ok(SearchResult::plain(Vec::new(), false, false, 0));
            }
            #[cfg(feature = "search-eval")]
            let (pool, docs) = self.search_words(input, &w.glossary_concepts, None, observe)?;
            #[cfg(not(feature = "search-eval"))]
            let docs = self.search_words(input, &w.glossary_concepts, None)?;
            let out = SearchResult::plain(docs, true, false, 0);
            #[cfg(feature = "search-eval")]
            let out = out.observed_pool(pool);
            return Ok(out);
        }
        let Some(q) = self.basic_query(input) else {
            return Ok(SearchResult::plain(Vec::new(), false, false, 0));
        };
        let definition = match &input.matcher {
            QueryMatcher::Definition(q) => Some(q),
            _ => None,
        };
        let top = self
            .searcher
            .search(
                q.as_ref(),
                &TopDocs::with_limit(gitfar_proto::SEARCH_CANDIDATE_POOL).order_by_score(),
            )
            .map_err(|e| e.to_string())?;
        let mut hits = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: TantivyDocument = self.searcher.doc(addr).map_err(|e| e.to_string())?;
            let is_test = doc.get_first(self.f.is_test).and_then(|v| v.as_u64()) == Some(1);
            let score = match input.prefer_tests {
                Some(prefer) if is_test == prefer => score + 100.0,
                _ => score,
            };
            let start_line = doc
                .get_first(self.f.start_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let end_line = doc
                .get_first(self.f.end_line)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let stored_symbol = text_of(&doc, self.f.symbol);
            let stored_owner = text_of(&doc, self.f.owner);
            let exact = definition.is_some_and(|q| {
                stored_symbol.as_deref() == Some(q.name_exact.as_str())
                    && q.owner_exact
                        .as_deref()
                        .is_none_or(|owner| stored_owner.as_deref() == Some(owner))
            });
            hits.push(HitDoc {
                repo: text_of(&doc, self.f.repo).unwrap_or_default(),
                path: text_of(&doc, self.f.path).unwrap_or_default(),
                start_line,
                end_line,
                lang: text_of(&doc, self.f.lang).unwrap_or_default(),
                // Token hits keep the lexical symbol contract (null); definitions expose names.
                symbol: definition.and(stored_symbol),
                snippet: text_of(&doc, self.f.snippet).unwrap_or_default(),
                score,
                is_test,
                exact,
            });
        }
        hits.sort_by(|a, b| {
            let by_exact = b.exact.cmp(&a.exact);
            // Treat floating-point noise between otherwise equal scores as a tie so ordering
            // falls back to canonical URL, path and start line as the contract requires.
            let by_score = if (b.score - a.score).abs() <= 1e-6 {
                Ordering::Equal
            } else {
                b.score.total_cmp(&a.score)
            };
            by_exact
                .then(by_score)
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        let out = SearchResult::plain(hits, false, false, 0);
        #[cfg(feature = "search-eval")]
        let out = out.observed_docs(observe);
        Ok(out)
    }
}

fn text_of(doc: &TantivyDocument, field: Field) -> Option<String> {
    doc.get_first(field)
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// The commit `HEAD` resolves to in a cached bare repo, read locally.
pub fn local_head(repo_path: &Path) -> Result<ObjectId, String> {
    let repo = gix::open_opts(repo_path, gix::open::Options::isolated())
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;
    let id = repo
        .rev_parse_single("HEAD")
        .map_err(|e| format!("resolve HEAD: {e}"))?;
    let commit = id
        .object()
        .map_err(|e| format!("read HEAD: {e}"))?
        .peel_to_commit()
        .map_err(|e| format!("peel HEAD: {e}"))?;
    Ok(commit.id)
}

/// Whether a full SHA resolves to a readable commit in the local bare repo.
pub fn commit_readable(repo_path: &Path, commit: &str) -> bool {
    let Ok(repo) = gix::open_opts(repo_path, gix::open::Options::isolated()) else {
        return false;
    };
    let readable = repo
        .rev_parse_single(commit)
        .ok()
        .and_then(|id| id.object().ok()?.peel_to_commit().ok())
        .is_some();
    readable
}

/// Shared engine slot: created lazily only when search is enabled and there is work to publish.
pub type Shared = Mutex<Option<Engine>>;

#[cfg(test)]
mod lock_retry_test {
    use super::*;

    #[test]
    fn open_existing_waits_for_a_briefly_inherited_lock() {
        let dir = tempfile::tempdir().unwrap();
        let limits = WriterLimits {
            threads: 4,
            memory: 60_000_000,
        };
        drop(Engine::create_at(dir.path(), limits, false).unwrap());
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(".tantivy-writer.lock"))
            .unwrap();
        lock.lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            drop(lock);
        });
        let opened = Engine::open_existing(dir.path(), limits);
        release.join().unwrap();
        assert!(matches!(opened, Ok(OpenExisting::Ready(_))));
    }
}
