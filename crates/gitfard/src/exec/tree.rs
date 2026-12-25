//! Flattened tree listings cached by tree OID, shared by `grep` and `list` (issue #47).
//!
//! Tree objects are immutable, so the sorted entry list of a tree can be reused across commits,
//! requests and cursor pages. Entries are stored relative to the cached tree and in git's tree
//! order: bytewise on the path, with directories sorted as if their name ended in `/`.

use std::cmp::Ordering;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};

use gitfar_proto::ErrorBody;
use gix::objs::tree::EntryMode;
use gix::ObjectId;
use quick_cache::Weighter;

use super::internal;

pub(crate) struct TreeEntry {
    pub path: String,
    pub oid: ObjectId,
    pub mode: EntryMode,
}

pub(crate) struct Listing {
    pub entries: Vec<TreeEntry>,
    weight: u64,
}

/// Cache key: tree OID. Value: flattened and sorted entries relative to that tree.
const CACHE_ITEMS: usize = 64;
const CACHE_BYTES: u64 = 64 << 20;
const ENTRY_OVERHEAD: u64 = 48;

#[derive(Clone)]
struct ByWeight;

impl Weighter<ObjectId, Arc<Listing>> for ByWeight {
    fn weight(&self, _: &ObjectId, v: &Arc<Listing>) -> u64 {
        v.weight
    }
}

static CACHE: OnceLock<quick_cache::sync::Cache<ObjectId, Arc<Listing>, ByWeight>> =
    OnceLock::new();

fn cache() -> &'static quick_cache::sync::Cache<ObjectId, Arc<Listing>, ByWeight> {
    CACHE
        .get_or_init(|| quick_cache::sync::Cache::with_weighter(CACHE_ITEMS, CACHE_BYTES, ByWeight))
}

#[cfg(test)]
pub(crate) static TRAVERSALS: AtomicUsize = AtomicUsize::new(0);

/// Flattened listing of `tree_id`. A cache hit does not open the tree object at all.
pub(crate) fn listing(
    repo: &gix::Repository,
    tree_id: ObjectId,
) -> Result<Arc<Listing>, ErrorBody> {
    if let Some(v) = cache().get(&tree_id) {
        return Ok(v);
    }
    let tree = repo.find_tree(tree_id).map_err(internal)?;
    let mut rec = gix::traverse::tree::Recorder::default();
    tree.traverse().breadthfirst(&mut rec).map_err(internal)?;
    let mut entries: Vec<TreeEntry> = rec
        .records
        .into_iter()
        .map(|e| TreeEntry {
            path: e.filepath.to_string(),
            oid: e.oid,
            mode: e.mode,
        })
        .collect();
    entries.sort_unstable_by(cmp_key);
    let weight = entries
        .iter()
        .map(|e| e.path.len() as u64 + ENTRY_OVERHEAD)
        .sum::<u64>()
        .max(1);
    #[cfg(test)]
    TRAVERSALS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let listing = Arc::new(Listing { entries, weight });
    cache().insert(tree_id, listing.clone());
    Ok(listing)
}

/// Result of resolving a `path` prefix from a root tree.
pub(crate) enum Resolved {
    Tree(ObjectId),
    Blob { path: String, oid: ObjectId },
    Missing,
}

/// Descends to a path prefix, returning the subtree, the exact blob, or nothing.
/// Submodules and symlinks are not searchable and resolve as missing.
pub(crate) fn resolve(root: &gix::Tree<'_>, prefix: &str) -> Result<Resolved, ErrorBody> {
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        return Ok(Resolved::Tree(root.id));
    }
    let Some(e) = root.lookup_entry_by_path(prefix).map_err(internal)? else {
        return Ok(Resolved::Missing);
    };
    if e.mode().is_tree() {
        Ok(Resolved::Tree(e.object_id()))
    } else if e.mode().is_blob() {
        Ok(Resolved::Blob {
            path: prefix.to_owned(),
            oid: e.object_id(),
        })
    } else {
        Ok(Resolved::Missing)
    }
}

/// Git's tree order: compare paths bytewise, treating a directory as if it ended in `/`.
fn cmp_key(a: &TreeEntry, b: &TreeEntry) -> Ordering {
    cmp_paths(&a.path, a.mode.is_tree(), &b.path, b.mode.is_tree())
}

fn cmp_paths(a: &str, a_tree: bool, b: &str, b_tree: bool) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut i = 0;
    loop {
        let x = virtual_byte(a, a_tree, i);
        let y = virtual_byte(b, b_tree, i);
        match (x, y) {
            (Some(x), Some(y)) if x == y => i += 1,
            (Some(x), Some(y)) => return x.cmp(&y),
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn virtual_byte(path: &[u8], tree: bool, i: usize) -> Option<u8> {
    if i < path.len() {
        Some(path[i])
    } else if tree && i == path.len() {
        Some(b'/')
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::atomic::Ordering;

    use tempfile::TempDir;

    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let o = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    #[test]
    fn listing_is_cached_and_prefix_resolves_to_subtree() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        git(work, &["init", "-q", "-b", "trunk"]);
        for (p, data) in [
            ("a/c", "c\n"),
            ("a-b", "dash\n"),
            ("a.b", "dot\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("src/sub/x", "x\n"),
        ] {
            let p = work.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        git(work, &["add", "-A"]);
        git(
            work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );

        let repo = gix::open(work).unwrap();
        let root = repo.head_commit().unwrap().tree().unwrap();
        cache().clear();

        TRAVERSALS.store(0, Ordering::SeqCst);
        let first = listing(&repo, root.id).unwrap();
        let second = listing(&repo, root.id).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(TRAVERSALS.load(Ordering::SeqCst), 1);
        let paths: Vec<&str> = first.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "a-b",
                "a.b",
                "a",
                "a/c",
                "src",
                "src/main.rs",
                "src/sub",
                "src/sub/x"
            ]
        );
        assert!(first
            .entries
            .iter()
            .find(|e| e.path == "a")
            .unwrap()
            .mode
            .is_tree());

        let Resolved::Tree(src) = resolve(&root, "src/").unwrap() else {
            panic!("src should resolve to a tree");
        };
        TRAVERSALS.store(0, Ordering::SeqCst);
        let sub = listing(&repo, src).unwrap();
        assert_eq!(TRAVERSALS.load(Ordering::SeqCst), 1);
        let paths: Vec<&str> = sub.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["main.rs", "sub", "sub/x"]);
        listing(&repo, src).unwrap();
        assert_eq!(TRAVERSALS.load(Ordering::SeqCst), 1);

        let Resolved::Blob { path, oid } = resolve(&root, "a/c").unwrap() else {
            panic!("a/c should resolve to a blob");
        };
        assert_eq!(path, "a/c");
        assert_eq!(
            oid,
            repo.rev_parse_single("HEAD:a/c")
                .unwrap()
                .object()
                .unwrap()
                .id
        );
        assert!(matches!(resolve(&root, "nope").unwrap(), Resolved::Missing));
    }
}
