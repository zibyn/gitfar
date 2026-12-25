//! Persistent index generations: side-by-side builds, atomic active-directory switch, restart
//! recovery and uniform disk accounting.
//!
//! Layout under `cache_dir` (never inside `repos/` or the startup-wiped `tmp/`):
//! - `search` — symlink to the active generation directory under `search.generations/`
//!   (a legacy real `search/` directory is still accepted and migrated on the first switch);
//! - `search.generations/gen-<n>/` — complete index generations (active and retained rollback);
//! - `search.generations/build-<n>/` — an in-progress replacement build.
//!
//! The symlink is authoritative for the active generation and the generation directories are
//! the complete set: switching, manual rollback, recovery and disk accounting all derive from
//! the filesystem, with one highest-numbered other complete generation retained as rollback.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub const GENERATIONS_DIR: &str = "search.generations";
const LEGACY_MANIFEST_FILE: &str = "search.manifest.json";

/// Persistent index bytes by lifecycle, counted without following the active symlink twice.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct IndexUsage {
    pub active: u64,
    pub building: u64,
    pub rollback: u64,
    pub total: u64,
}

/// Result of switching the active symlink to a freshly validated generation.
#[derive(Debug, Clone)]
pub struct Switched {
    pub generation: String,
    pub previous: Option<String>,
}

fn gens_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join(GENERATIONS_DIR)
}

fn remove_legacy_manifest(cache_dir: &Path) {
    let _ = fs::remove_file(cache_dir.join(LEGACY_MANIFEST_FILE));
}

fn active_link(cache_dir: &Path) -> PathBuf {
    cache_dir.join("search")
}

fn has_index(dir: &Path) -> bool {
    dir.join("meta.json").is_file()
}

fn is_generation_dir(dir: &Path) -> bool {
    dir.is_dir() && has_index(dir)
}

/// The generation name a symlink points to, when it points inside `search.generations/`.
fn link_target_name(cache_dir: &Path, link: &Path) -> Option<String> {
    let target = fs::read_link(link).ok()?;
    let resolved = if target.is_absolute() {
        target
    } else {
        cache_dir.join(target)
    };
    let gens = gens_dir(cache_dir);
    let parent = resolved.parent()?;
    if parent == gens {
        resolved
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn gen_path(cache_dir: &Path, name: &str) -> PathBuf {
    gens_dir(cache_dir).join(name)
}

fn generation_number(name: &str) -> u64 {
    name.strip_prefix("gen-")
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// Complete `gen-*` directories, ordered by generation number.
fn complete_generations(cache_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(gens_dir(cache_dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name.starts_with("gen-") && is_generation_dir(&entry.path())).then_some(name)
        })
        .collect();
    names.sort_by_key(|name| generation_number(name));
    names
}

fn next_number(cache_dir: &Path) -> u64 {
    let mut max = 0u64;
    if let Ok(entries) = fs::read_dir(gens_dir(cache_dir)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let digits = name
                .strip_prefix("gen-")
                .or_else(|| name.strip_prefix("build-"));
            if let Some(n) = digits.and_then(|d| d.parse::<u64>().ok()) {
                max = max.max(n);
            }
        }
    }
    max + 1
}

/// Creates a fresh, uniquely named in-progress build directory under `search.generations/`.
pub fn create_build_dir(cache_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(gens_dir(cache_dir))
        .map_err(|e| format!("{}: {e}", gens_dir(cache_dir).display()))?;
    let n = next_number(cache_dir);
    let dir = gen_path(cache_dir, &format!("build-{n}"));
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// Removes an aborted build directory and any empty generations container if it became empty.
pub fn discard_build(build_dir: &Path) {
    let _ = fs::remove_dir_all(build_dir);
}

fn replace_symlink(cache_dir: &Path, generation: &str) -> Result<(), String> {
    let link = active_link(cache_dir);
    let tmp = cache_dir.join(format!(".search.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let target = Path::new(GENERATIONS_DIR).join(generation);
    symlink(&target, &tmp).map_err(|e| format!("create active index link: {e}"))?;
    if link.is_dir() && !fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        // A legacy real directory should have been migrated; refuse to clobber it silently.
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "{} is a directory; migrate it before switching",
            link.display()
        ));
    }
    fs::rename(&tmp, &link).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("activate search generation {generation}: {e}")
    })
}

fn legacy_dir_active(cache_dir: &Path) -> bool {
    let link = active_link(cache_dir);
    fs::symlink_metadata(&link).is_ok_and(|m| m.is_dir() && !m.is_symlink())
}

/// Complete generation named by the active symlink, if the link is valid.
fn linked_complete_generation(cache_dir: &Path) -> Option<String> {
    let link = active_link(cache_dir);
    if !fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        return None;
    }
    link_target_name(cache_dir, &link).filter(|n| is_generation_dir(&gen_path(cache_dir, n)))
}

/// Moves a legacy real `search/` directory into the generations store and points the symlink at
/// it, so a side-by-side rebuild never overwrites the old directory. Returns its generation name.
fn migrate_legacy_dir(cache_dir: &Path) -> Result<Option<String>, String> {
    if !legacy_dir_active(cache_dir) {
        return Ok(current_generation(cache_dir));
    }
    let link = active_link(cache_dir);
    fs::create_dir_all(gens_dir(cache_dir)).map_err(|e| e.to_string())?;
    let n = next_number(cache_dir);
    let name = format!("gen-{n}");
    let dest = gen_path(cache_dir, &name);
    fs::rename(&link, &dest).map_err(|e| format!("migrate legacy search dir: {e}"))?;
    if let Err(e) = replace_symlink(cache_dir, &name) {
        // Best-effort rollback to the real directory layout.
        let _ = fs::remove_file(&link);
        let _ = fs::rename(&dest, &link);
        return Err(e);
    }
    Ok(Some(name))
}

/// Promotes a validated build directory to the active generation atomically. A legacy directory
/// layout is migrated first; a crash before or after the symlink swap is resolved by [`recover`].
pub fn activate(cache_dir: &Path, build_dir: &Path) -> Result<Switched, String> {
    let old_current = migrate_legacy_dir(cache_dir)?;

    let n = next_number(cache_dir);
    let new_name = format!("gen-{n}");
    let new_dir = gen_path(cache_dir, &new_name);
    fs::rename(build_dir, &new_dir)
        .map_err(|e| format!("promote build {}: {e}", build_dir.display()))?;

    if let Err(e) = replace_symlink(cache_dir, &new_name) {
        // The swap never happened: keep the old generation active and restore the build dir.
        let _ = fs::rename(&new_dir, build_dir);
        return Err(e);
    }

    // Keep the new active generation and the previous one for rollback; drop any other
    // generation left from older switches.
    cleanup_builds(
        cache_dir,
        &[new_name.as_str(), old_current.as_deref().unwrap_or("")],
    );
    Ok(Switched {
        generation: new_name,
        previous: old_current,
    })
}

/// Resolves restart state from the filesystem: the active symlink when valid, otherwise the
/// highest complete generation, repairing the link. Cleans crashed builds and extra generations,
/// keeping only the active generation and the highest other complete generation as rollback.
pub fn recover(cache_dir: &Path) {
    remove_legacy_manifest(cache_dir);
    let link = active_link(cache_dir);
    if legacy_dir_active(cache_dir) {
        // Legacy real directory: keep it active; clean stale in-progress builds only.
        cleanup_in_progress(cache_dir);
        return;
    }
    let names = complete_generations(cache_dir);
    let link_name = linked_complete_generation(cache_dir);
    let current = link_name.clone().or_else(|| names.last().cloned());

    let Some(current) = current else {
        // Broken link or no complete generation: clear stale artifacts so the next build starts clean.
        if fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
            let _ = fs::remove_file(&link);
        }
        cleanup_in_progress(cache_dir);
        let _ = fs::remove_dir_all(gens_dir(cache_dir));
        return;
    };

    if link_name.as_deref() != Some(current.as_str()) {
        let _ = replace_symlink(cache_dir, &current);
    }

    let previous = highest_other_generation(&names, &current);
    cleanup_builds(
        cache_dir,
        &[current.as_str(), previous.as_deref().unwrap_or("")],
    );
}

fn cleanup_builds(cache_dir: &Path, keep: &[&str]) {
    let Ok(entries) = fs::read_dir(gens_dir(cache_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("build-")
            || (name.starts_with("gen-") && !keep.contains(&name.as_str()))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn cleanup_in_progress(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(gens_dir(cache_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("build-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Generation name currently active: the valid `search` symlink target, or the highest complete
/// `gen-*` when the link is missing or unusable; `None` for a legacy real `search/` directory
/// or an absent index.
pub fn current_generation(cache_dir: &Path) -> Option<String> {
    if legacy_dir_active(cache_dir) {
        return None;
    }
    linked_complete_generation(cache_dir).or_else(|| complete_generations(cache_dir).pop())
}

/// Highest numbered complete generation other than `current`.
fn highest_other_generation(names: &[String], current: &str) -> Option<String> {
    names
        .iter()
        .rev()
        .find(|name| name.as_str() != current)
        .cloned()
}

/// Retained rollback generation name: the highest numbered complete generation other than the
/// active one, when one exists.
pub fn current_previous(cache_dir: &Path) -> Option<String> {
    let current = current_generation(cache_dir)?;
    let names = complete_generations(cache_dir);
    highest_other_generation(&names, &current)
}

/// Whether a complete retained rollback directory is available.
pub fn rollback_available(cache_dir: &Path) -> bool {
    current_previous(cache_dir).is_some()
}

/// Disk accounting for every persistent index directory under `cache_dir`. All generations
/// (active, in-progress build and retained rollback) live under one directory tree and are
/// scanned once; a legacy real `search/` directory is counted directly.
pub fn index_usage(cache_dir: &Path) -> IndexUsage {
    let link = active_link(cache_dir);
    let gens = gens_dir(cache_dir);
    let is_link = fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink());
    let legacy_bytes = if !is_link && link.is_dir() {
        crate::cache::dir_size(&link)
    } else {
        0
    };
    let mut entries: Vec<(String, u64)> = Vec::new();
    if let Ok(read) = fs::read_dir(&gens) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.is_dir() {
                entries.push((name, crate::cache::dir_size(&path)));
            }
        }
    }
    if legacy_bytes == 0 && entries.is_empty() {
        return IndexUsage::default();
    }
    let size_of = |name: &str| {
        entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, size)| *size)
            .unwrap_or(0)
    };
    let total_gens: u64 = entries.iter().map(|(_, size)| *size).sum();
    let active_name = if legacy_bytes > 0 {
        None
    } else {
        current_generation(cache_dir).filter(|n| entries.iter().any(|(e, _)| e == n))
    };
    let previous_name = current_previous(cache_dir)
        .filter(|n| entries.iter().any(|(e, _)| e == n))
        .filter(|n| Some(n) != active_name.as_ref());

    let active = if legacy_bytes > 0 {
        legacy_bytes
    } else {
        active_name.as_deref().map(size_of).unwrap_or(0)
    };
    let rollback = previous_name.as_deref().map(size_of).unwrap_or(0);
    let building: u64 = entries
        .iter()
        .filter(|(name, _)| name.starts_with("build-"))
        .map(|(_, size)| *size)
        .sum();
    IndexUsage {
        active,
        building,
        rollback,
        total: legacy_bytes + total_gens,
    }
}
