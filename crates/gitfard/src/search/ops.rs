//! Persistent index generations: side-by-side builds, atomic active-directory switch, restart
//! recovery and uniform disk accounting.
//!
//! Layout under `cache_dir` (never inside `repos/` or the startup-wiped `tmp/`):
//! - `search` — symlink to the active generation directory under `search.generations/`
//!   (a legacy real `search/` directory is still accepted and migrated on the first switch);
//! - `search.generations/gen-<n>/` — complete index generations (active and retained rollback);
//! - `search.generations/build-<n>/` — an in-progress replacement build;
//! - `search.manifest.json` — current/previous/pending generation ids and rules, used to pin
//!   the last successful switch across crashes and restarts.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const GENERATIONS_DIR: &str = "search.generations";
pub const MANIFEST_FILE: &str = "search.manifest.json";

/// Persistent index bytes by lifecycle, counted without following the active symlink twice.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct IndexUsage {
    pub active: u64,
    pub building: u64,
    pub rollback: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    current: Option<String>,
    #[serde(default)]
    previous: Option<String>,
    #[serde(default)]
    pending: Option<String>,
    #[serde(default)]
    rules: Option<String>,
    #[serde(default)]
    switched_at_unix: Option<u64>,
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

fn manifest_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(MANIFEST_FILE)
}

fn active_link(cache_dir: &Path) -> PathBuf {
    cache_dir.join("search")
}

fn read_manifest(cache_dir: &Path) -> Option<Manifest> {
    let raw = fs::read_to_string(manifest_path(cache_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_manifest(cache_dir: &Path, manifest: &Manifest) -> Result<(), String> {
    let _ = fs::create_dir_all(cache_dir);
    let tmp = cache_dir.join(format!(".{MANIFEST_FILE}.tmp-{}", std::process::id()));
    let data = serde_json::to_vec_pretty(manifest).map_err(|e| e.to_string())?;
    fs::write(&tmp, data)
        .and_then(|_| fs::rename(&tmp, manifest_path(cache_dir)))
        .map_err(|e| format!("write search manifest: {e}"))?;
    Ok(())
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

/// Moves a legacy real `search/` directory into the generations store and points the symlink at
/// it, so a side-by-side rebuild never overwrites the old directory. Returns its generation name.
fn migrate_legacy_dir(cache_dir: &Path, manifest: &mut Manifest) -> Result<Option<String>, String> {
    let link = active_link(cache_dir);
    let Ok(meta) = fs::symlink_metadata(&link) else {
        return Ok(None);
    };
    if meta.is_symlink() {
        return Ok(link_target_name(cache_dir, &link));
    }
    if !meta.is_dir() {
        return Ok(None);
    }
    fs::create_dir_all(gens_dir(cache_dir)).map_err(|e| e.to_string())?;
    let n = next_number(cache_dir);
    let name = format!("gen-{n}");
    let dest = gen_path(cache_dir, &name);
    fs::rename(&link, &dest).map_err(|e| format!("migrate legacy search dir: {e}"))?;
    // Journal the migration before exposing the symlink so a crash cannot lose the directory.
    manifest.previous = manifest
        .previous
        .take()
        .filter(|p| p != &name && is_generation_dir(&gen_path(cache_dir, p)));
    manifest.current = Some(name.clone());
    manifest.pending = None;
    write_manifest(cache_dir, manifest)?;
    if let Err(e) = replace_symlink(cache_dir, &name) {
        // Best-effort rollback to the real directory layout.
        let _ = fs::remove_file(active_link(cache_dir));
        let _ = fs::rename(&dest, &link);
        return Err(e);
    }
    Ok(Some(name))
}

/// Promotes a validated build directory to the active generation atomically. A legacy directory
/// layout is migrated first; a crash before or after the symlink swap is resolved by [`recover`].
pub fn activate(cache_dir: &Path, build_dir: &Path, rules: &str) -> Result<Switched, String> {
    let mut manifest = read_manifest(cache_dir).unwrap_or_default();
    let old_current = migrate_legacy_dir(cache_dir, &mut manifest)?;
    let old_previous = manifest
        .previous
        .clone()
        .filter(|p| Some(p) != old_current.as_ref() && is_generation_dir(&gen_path(cache_dir, p)));

    let n = next_number(cache_dir);
    let new_name = format!("gen-{n}");
    let new_dir = gen_path(cache_dir, &new_name);
    fs::rename(build_dir, &new_dir)
        .map_err(|e| format!("promote build {}: {e}", build_dir.display()))?;

    manifest.current = old_current.clone();
    manifest.previous = old_previous.clone();
    manifest.pending = Some(new_name.clone());
    manifest.rules = Some(rules.to_owned());
    manifest.switched_at_unix = None;
    if let Err(e) = write_manifest(cache_dir, &manifest) {
        let _ = fs::rename(&new_dir, build_dir);
        return Err(e);
    }

    if let Err(e) = replace_symlink(cache_dir, &new_name) {
        // The swap never happened: restore the old manifest and keep the old directory active.
        manifest.pending = None;
        let _ = write_manifest(cache_dir, &manifest);
        let _ = fs::rename(&new_dir, build_dir);
        return Err(e);
    }

    manifest.current = Some(new_name.clone());
    manifest.previous = old_current.clone();
    manifest.pending = None;
    manifest.switched_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs());
    let write_res = write_manifest(cache_dir, &manifest);
    if let Some(old) = &old_previous {
        if Some(old) != old_current.as_ref() && old != &new_name {
            let _ = fs::remove_dir_all(gen_path(cache_dir, old));
        }
    }
    write_res?;
    Ok(Switched {
        generation: new_name,
        previous: old_current,
    })
}

/// Resolves restart state: the active symlink (authoritative for the last successful switch),
/// falling back to the manifest and then to any complete generation. Cleans crashed builds and
/// generations older than the retained rollback, and repairs the symlink if needed.
pub fn recover(cache_dir: &Path) {
    let link = active_link(cache_dir);
    let link_meta = fs::symlink_metadata(&link);
    let is_link = link_meta.as_ref().is_ok_and(|m| m.is_symlink());
    if link_meta
        .as_ref()
        .is_ok_and(|m| m.is_dir() && !m.is_symlink())
    {
        // Legacy real directory: keep it active; clean stale in-progress builds only.
        cleanup_in_progress(cache_dir);
        return;
    }
    let manifest = read_manifest(cache_dir);
    let mut names: Vec<String> = fs::read_dir(gens_dir(cache_dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("gen-") && is_generation_dir(&e.path())).then_some(name)
        })
        .collect();
    names.sort_by_key(|name| generation_number(name));

    let link_name = if is_link {
        link_target_name(cache_dir, &link).filter(|n| is_generation_dir(&gen_path(cache_dir, n)))
    } else {
        None
    };
    let manifest = manifest.unwrap_or_default();
    let current = link_name
        .clone()
        .or_else(|| {
            manifest
                .current
                .clone()
                .filter(|n| is_generation_dir(&gen_path(cache_dir, n)))
        })
        .or_else(|| {
            manifest
                .previous
                .clone()
                .filter(|n| is_generation_dir(&gen_path(cache_dir, n)))
        })
        .or_else(|| names.last().cloned());

    let Some(current) = current else {
        // Broken link or no complete generation: clear stale artifacts so the next build starts clean.
        if is_link {
            let _ = fs::remove_file(&link);
        }
        cleanup_in_progress(cache_dir);
        let _ = fs::remove_dir_all(gens_dir(cache_dir));
        let _ = fs::remove_file(manifest_path(cache_dir));
        return;
    };

    if !(is_link && link_name.as_deref() == Some(current.as_str())) {
        let _ = replace_symlink(cache_dir, &current);
    }

    let previous = if manifest.current.as_deref() == Some(current.as_str()) {
        manifest.previous.clone()
    } else if manifest.pending.as_deref() == Some(current.as_str())
        || manifest.previous.as_deref() == Some(current.as_str())
    {
        // Crash between symlink swap and manifest finalize, or an operator rollback via symlink:
        // the previously active generation becomes the retained rollback.
        manifest.current.clone()
    } else {
        manifest.previous.clone()
    }
    .filter(|p| p != &current && is_generation_dir(&gen_path(cache_dir, p)));

    // Keep exactly the active generation and one retained rollback; drop crashed builds/orphans.
    cleanup_builds(
        cache_dir,
        &[current.as_str(), previous.as_deref().unwrap_or("")],
    );
    let resolved = Manifest {
        current: Some(current),
        previous,
        pending: None,
        rules: manifest.rules,
        switched_at_unix: manifest.switched_at_unix,
    };
    let _ = write_manifest(cache_dir, &resolved);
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

/// Generation name currently active (following the symlink or manifest); `None` for a legacy
/// real `search/` directory or an absent index.
pub fn current_generation(cache_dir: &Path) -> Option<String> {
    let link = active_link(cache_dir);
    if fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        if let Some(name) = link_target_name(cache_dir, &link) {
            if is_generation_dir(&gen_path(cache_dir, &name)) {
                return Some(name);
            }
        }
    }
    read_manifest(cache_dir)
        .and_then(|m| m.current)
        .filter(|n| is_generation_dir(&gen_path(cache_dir, n)))
}

/// Retained rollback generation name, when one exists and differs from the active generation.
pub fn current_previous(cache_dir: &Path) -> Option<String> {
    let current = current_generation(cache_dir)?;
    read_manifest(cache_dir)
        .and_then(|m| m.previous)
        .filter(|p| p != &current && is_generation_dir(&gen_path(cache_dir, p)))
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
    let manifest = read_manifest(cache_dir).unwrap_or_default();
    let link_name = if is_link {
        link_target_name(cache_dir, &link).filter(|n| entries.iter().any(|(e, _)| e == n))
    } else {
        None
    };
    let active_name = link_name.or_else(|| {
        (!is_link && legacy_bytes == 0)
            .then(|| {
                manifest
                    .current
                    .clone()
                    .filter(|n| entries.iter().any(|(e, _)| e == n))
            })
            .flatten()
    });
    let previous_name = manifest
        .previous
        .filter(|n| entries.iter().any(|(e, _)| e == n))
        .filter(|n| Some(n) != active_name.as_ref());
    let pending_name = manifest
        .pending
        .filter(|n| entries.iter().any(|(e, _)| e == n))
        .filter(|n| Some(n) != active_name.as_ref() && Some(n) != previous_name.as_ref());

    let active = if legacy_bytes > 0 {
        legacy_bytes
    } else {
        active_name.as_deref().map(size_of).unwrap_or(0)
    };
    let rollback = previous_name.as_deref().map(size_of).unwrap_or(0);
    let mut building = pending_name.as_deref().map(size_of).unwrap_or(0);
    building += entries
        .iter()
        .filter(|(name, _)| name.starts_with("build-"))
        .map(|(_, size)| *size)
        .sum::<u64>();
    IndexUsage {
        active,
        building,
        rollback,
        total: legacy_bytes + total_gens,
    }
}
