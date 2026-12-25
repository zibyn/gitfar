//! Embedded Tantivy index: one writer, manual reader reload, whole-repo replacement and
//! pre-truncation repo/lang/path filtering.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use gix::ObjectId;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery, TermSetQuery};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TantivyDocument, TextFieldIndexing,
    TextOptions, Value as _, STRING,
};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term};

use super::text::{self, RULES};

const WRITER_BYTES: usize = 50_000_000;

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
    is_test: Field,
    commit: Field,
    rules: Field,
    stats: Field,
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
            is_test: f("is_test")?,
            commit: f("commit")?,
            rules: f("rules")?,
            stats: f("stats")?,
        })
    }
}

fn stored_text() -> TextOptions {
    TextOptions::default().set_stored()
}

fn build_schema() -> Schema {
    let mut b = Schema::builder();
    let stored_string = || STRING | tantivy::schema::STORED;
    let stored_u64 = || NumericOptions::default().set_stored();
    b.add_text_field("repo", stored_string());
    b.add_text_field("kind", STRING);
    b.add_text_field("path", stored_string());
    b.add_text_field("lang", stored_string());
    b.add_text_field(
        "tokens",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("raw")
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        ),
    );
    b.add_text_field("path_prefixes", STRING);
    b.add_u64_field("start_line", stored_u64());
    b.add_u64_field("end_line", stored_u64());
    b.add_text_field("snippet", stored_text());
    b.add_text_field("blob_oid", stored_string());
    b.add_text_field("symbol", stored_string());
    b.add_u64_field("is_test", stored_u64());
    b.add_text_field("commit", stored_string());
    b.add_text_field("rules", stored_string());
    b.add_text_field("stats", stored_text());
    b.build()
}

pub struct Engine {
    writer: IndexWriter,
    reader: IndexReader,
    f: Fields,
}

#[derive(Clone)]
pub struct Snapshot {
    searcher: tantivy::Searcher,
    f: Fields,
}

pub struct RepoState {
    pub commit: String,
    pub rules: String,
}

pub struct QueryInput {
    /// Authorised target repos, used as a mandatory term-set filter.
    pub repos: Vec<String>,
    pub tokens: Vec<String>,
    pub lang: Option<String>,
    pub path_prefix: Option<String>,
    /// `Some(true)` prefers test segments, `Some(false)` implementation segments.
    pub prefer_tests: Option<bool>,
}

pub struct HitDoc {
    pub repo: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub lang: String,
    pub symbol: Option<String>,
    pub snippet: String,
    pub score: f32,
}

#[derive(Default)]
struct Stats {
    files: u64,
    segments: u64,
    bytes: u64,
    skipped: BTreeMap<&'static str, u64>,
}

impl Stats {
    fn skip(&mut self, reason: &'static str) {
        *self.skipped.entry(reason).or_default() += 1;
    }

    fn json(&self) -> String {
        serde_json::json!({
            "files": self.files,
            "segments": self.segments,
            "bytes": self.bytes,
            "skipped": self.skipped,
        })
        .to_string()
    }
}

impl Engine {
    pub fn open_or_create(root: &Path) -> Result<Engine, String> {
        let (index, schema) = if root.join("meta.json").exists() {
            let index = Index::open_in_dir(root).map_err(|e| e.to_string())?;
            let schema = index.schema();
            (index, schema)
        } else {
            std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
            let schema = build_schema();
            let index = Index::create_in_dir(root, schema.clone()).map_err(|e| e.to_string())?;
            (index, schema)
        };
        let f = Fields::new(&schema)?;
        let writer = index.writer(WRITER_BYTES).map_err(|e| e.to_string())?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(|e| format!("search reader: {e}"))?;
        Ok(Engine { writer, reader, f })
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            searcher: self.reader.searcher(),
            f: self.f,
        }
    }

    /// Current repo state read from the reader's committed view.
    pub fn state_now(&self, repo: &str) -> Result<Option<RepoState>, String> {
        self.snapshot().state(repo)
    }

    /// Replaces every chunk and the state marker of `url` from one pinned commit, then commits
    /// and explicitly reloads before the new view becomes searchable.
    pub fn replace_repo(
        &mut self,
        url: &str,
        path: &Path,
        commit_id: ObjectId,
    ) -> Result<(), String> {
        let repo = gix::open_opts(path, gix::open::Options::isolated())
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        let commit = repo
            .find_commit(commit_id)
            .map_err(|e| format!("commit {commit_id}: {e}"))?;
        let tree = commit.tree().map_err(|e| e.to_string())?;
        let mut rec = gix::traverse::tree::Recorder::default();
        tree.traverse()
            .breadthfirst(&mut rec)
            .map_err(|e| e.to_string())?;

        let mut stats = Stats::default();
        let result = (|| -> Result<(), String> {
            self.writer
                .delete_term(Term::from_field_text(self.f.repo, url));
            let mut blobs: Vec<(String, ObjectId)> = Vec::new();
            for e in rec.records {
                if e.mode.is_tree() {
                    continue;
                }
                if !e.mode.is_blob() {
                    stats.skip("not_regular");
                    continue;
                }
                match std::str::from_utf8(e.filepath.as_ref()) {
                    Ok(p) => blobs.push((p.to_owned(), e.oid)),
                    Err(_) => stats.skip(text::Skip::UnreadablePath.as_str()),
                }
            }
            blobs.sort_by(|a, b| a.0.cmp(&b.0));
            for (file_path, oid) in blobs {
                let obj = repo
                    .find_object(oid)
                    .map_err(|e| format!("blob {oid}: {e}"))?;
                let segs = match text::segments(&file_path, &oid.to_string(), &obj.data) {
                    Ok(s) => s,
                    Err(reason) => {
                        stats.skip(reason.as_str());
                        continue;
                    }
                };
                stats.files += 1;
                stats.bytes += obj.data.len() as u64;
                for seg in segs {
                    let mut doc = TantivyDocument::new();
                    doc.add_text(self.f.kind, "chunk");
                    doc.add_text(self.f.repo, url);
                    doc.add_text(self.f.path, &seg.path);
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
                    self.writer.add_document(doc).map_err(|e| e.to_string())?;
                    stats.segments += 1;
                }
            }
            // The marker is committed in the same transaction as the chunks.
            let mut state = TantivyDocument::new();
            state.add_text(self.f.kind, "state");
            state.add_text(self.f.repo, url);
            state.add_text(self.f.commit, commit_id.to_string());
            state.add_text(self.f.rules, RULES);
            state.add_text(self.f.stats, stats.json());
            self.writer.add_document(state).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = self.writer.rollback();
            return Err(e);
        }
        if let Err(e) = self.writer.commit() {
            let _ = self.writer.rollback();
            return Err(format!("commit search index: {e}"));
        }
        self.reader
            .reload()
            .map_err(|e| format!("reload search reader: {e}"))?;
        Ok(())
    }
}

impl Snapshot {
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
        Ok(Some(RepoState {
            commit: text_of(&doc, self.f.commit).unwrap_or_default(),
            rules: text_of(&doc, self.f.rules).unwrap_or_default(),
        }))
    }

    /// One Searcher serves filtering, matching and hit metadata for the whole query.
    pub fn search(&self, input: &QueryInput) -> Result<Vec<HitDoc>, String> {
        if input.repos.is_empty() || input.tokens.is_empty() {
            return Ok(Vec::new());
        }
        let mut subs: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let repo_terms: Vec<Term> = input
            .repos
            .iter()
            .map(|r| Term::from_field_text(self.f.repo, r))
            .collect();
        subs.push((Occur::Must, Box::new(TermSetQuery::new(repo_terms))));
        subs.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(self.f.kind, "chunk"),
                IndexRecordOption::Basic,
            )),
        ));
        for token in &input.tokens {
            subs.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.f.tokens, token),
                    IndexRecordOption::WithFreqsAndPositions,
                )),
            ));
        }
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
        let q = BooleanQuery::new(subs);
        let top = self
            .searcher
            .search(
                &q,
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
            hits.push(HitDoc {
                repo: text_of(&doc, self.f.repo).unwrap_or_default(),
                path: text_of(&doc, self.f.path).unwrap_or_default(),
                start_line,
                end_line,
                lang: text_of(&doc, self.f.lang).unwrap_or_default(),
                symbol: text_of(&doc, self.f.symbol),
                snippet: text_of(&doc, self.f.snippet).unwrap_or_default(),
                score,
            });
        }
        hits.sort_by(|a, b| {
            // Treat floating-point noise between otherwise equal scores as a tie so ordering
            // falls back to canonical URL, path and start line as the contract requires.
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
        Ok(hits)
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

pub fn with_engine<T>(
    slot: &Shared,
    root: &Path,
    f: impl FnOnce(&mut Engine) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = slot
        .lock()
        .map_err(|_| "search engine lock poisoned".to_owned())?;
    if guard.is_none() {
        *guard = Some(Engine::open_or_create(root)?);
    }
    f(guard.as_mut().unwrap())
}
