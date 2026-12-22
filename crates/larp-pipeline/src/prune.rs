//! Size-bounded pruning of the on-disk caches.
//!
//! The caches under `LARP_CACHE_DIR` (translated shaders, compiled pipeline
//! blobs, the lists of the title's creations) are content-addressed and may
//! be deleted at any time: a miss only costs the work again. Entries are
//! never removed once written, so the folders grow with every run and every
//! translation. This module bounds them by total size.
//!
//! A prune is a startup sweep, before anything of the run is written: it
//! takes whole files, oldest first (by modification time), until the folder
//! is at most its budget. It never takes an entry modified at or after the
//! run started ([`run_start`]): what this run wrote or appended is in use.
//! A caller may also name entries in use ([`prune`]'s `in_use`): the writers'
//! files, or one another process holds.
//!
//! Each store has its own cap, in MB: `LARP_SHADER_CACHE_MB` for the
//! translated shaders and `LARP_PIPELINE_CACHE_MB` for the compiled
//! pipelines and the lists of creations. The defaults are generous: they are
//! several times what a full run of the title writes, so a prune is a rare
//! event and a normal run keeps every entry. A cap of `0` empties the
//! folder (of entries older than the run).

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The cap of the translated shaders, in MB.
pub const SHADER_CACHE_MB: &str = "LARP_SHADER_CACHE_MB";
/// The default cap of the translated shaders, in MB: generous next to the
/// ~800 MB a full run writes.
pub const DEFAULT_SHADER_CACHE_MB: u64 = 2048;
/// The cap of the compiled pipelines and the creation lists, in MB.
pub const PIPELINE_CACHE_MB: &str = "LARP_PIPELINE_CACHE_MB";
/// The default cap of the pipelines' folder, in MB: generous next to the
/// ~700 MB of blobs and the ~240 MB of creation lists a full run writes.
pub const DEFAULT_PIPELINE_CACHE_MB: u64 = 4096;

/// Bytes in a megabyte as the caps count them (MiB).
pub const MIB: u64 = 1 << 20;

/// When this process started: the floor of what a prune may take. An entry
/// modified at or after it belongs to this run and is kept.
pub fn run_start() -> SystemTime {
    static START: std::sync::OnceLock<SystemTime> = std::sync::OnceLock::new();
    *START.get_or_init(SystemTime::now)
}

/// The cap in bytes for `value` (a count of MB), or `default_mb` when it is
/// unset, empty or not a number. Saturates rather than overflowing.
pub fn cap_bytes(value: Option<&OsStr>, default_mb: u64) -> u64 {
    value
        .and_then(OsStr::to_str)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default_mb)
        .saturating_mul(MIB)
}

/// [`cap_bytes`] for the environment variable `var`.
pub fn cap_from_env(var: &str, default_mb: u64) -> u64 {
    cap_bytes(std::env::var_os(var).as_deref(), default_mb)
}

/// One file a prune may take.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub len: u64,
    pub modified: SystemTime,
}

/// What a prune did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Bytes below the root before the prune.
    pub before: u64,
    /// Bytes below the root after it.
    pub after: u64,
    /// Files removed.
    pub removed: usize,
    /// Files left.
    pub kept: usize,
}

/// Which of `entries` to remove, oldest first, until the total is at most
/// `budget`: never one modified at or after `keep_since`, never one `in_use`
/// says is. The entries are taken in modification-time order, so the entries
/// a run has not touched lately go first.
pub fn plan(
    entries: &[Entry],
    budget: u64,
    keep_since: SystemTime,
    in_use: &dyn Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let total: u64 = entries.iter().map(|e| e.len).sum();
    if total <= budget {
        return Vec::new();
    }
    let mut order: Vec<&Entry> = entries.iter().collect();
    order.sort_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.path.cmp(&b.path)));
    let mut remaining = total;
    let mut remove = Vec::new();
    for entry in order {
        if remaining <= budget {
            break;
        }
        // Sorted: every entry from here on is at least as new, so kept too.
        if entry.modified >= keep_since {
            break;
        }
        if in_use(&entry.path) {
            continue;
        }
        remove.push(entry.path.clone());
        remaining -= entry.len;
    }
    remove
}

/// Prunes the files below `root` to `budget` bytes ([`plan`]), then removes
/// the folders left empty (never `root` itself). A file that cannot be
/// removed (one another process holds) is kept and counted. A missing root
/// is not an error: nothing to do.
pub fn prune(
    root: &Path,
    budget: u64,
    keep_since: SystemTime,
    in_use: &dyn Fn(&Path) -> bool,
) -> io::Result<Pruned> {
    let entries = collect(root)?;
    let before: u64 = entries.iter().map(|e| e.len).sum();
    let remove = plan(&entries, budget, keep_since, in_use);
    let wanted: std::collections::HashSet<&Path> = remove.iter().map(PathBuf::as_path).collect();
    let mut removed_bytes = 0u64;
    let mut removed = 0usize;
    for entry in &entries {
        if !wanted.contains(entry.path.as_path()) {
            continue;
        }
        match std::fs::remove_file(&entry.path) {
            Ok(()) => {
                removed_bytes += entry.len;
                removed += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                removed_bytes += entry.len;
                removed += 1;
            }
            Err(e) => {
                tracing::debug!(path = %entry.path.display(), error = %e, "cache prune: an entry was not removed");
            }
        }
    }
    if removed > 0 {
        remove_empty_dirs(root);
    }
    Ok(Pruned {
        before,
        after: before - removed_bytes,
        removed,
        kept: entries.len() - removed,
    })
}

/// Every file below `root`, with its length and modification time. A file
/// whose metadata cannot be read, or one with no modification time, is left
/// out (and so never taken).
fn collect(root: &Path) -> io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let listing = match std::fs::read_dir(&dir) {
            Ok(listing) => listing,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in listing {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file()
                && let Ok(modified) = meta.modified()
            {
                found.push(Entry { path, len: meta.len(), modified });
            }
        }
    }
    Ok(found)
}

/// Removes the folders below `root` that pruning left empty, deepest first.
fn remove_empty_dirs(root: &Path) {
    let mut dirs = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&dir) else { continue };
        for entry in listing.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(entry.path());
            }
        }
        if dir != root {
            dirs.push(dir);
        }
    }
    // Deepest first: a parent is empty only after its children are gone.
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn entry(name: &str, len: u64, modified: u64) -> Entry {
        Entry { path: PathBuf::from(name), len, modified: at(modified) }
    }

    fn never(_: &Path) -> bool {
        false
    }

    #[test]
    fn caps_are_mb_and_fall_back_when_unset_or_not_a_number() {
        assert_eq!(cap_bytes(None, 5), 5 * MIB);
        assert_eq!(cap_bytes(Some(OsStr::new("7")), 5), 7 * MIB);
        assert_eq!(cap_bytes(Some(OsStr::new("  12 ")), 5), 12 * MIB);
        assert_eq!(cap_bytes(Some(OsStr::new("")), 5), 5 * MIB);
        assert_eq!(cap_bytes(Some(OsStr::new("nope")), 5), 5 * MIB);
        assert_eq!(cap_bytes(Some(OsStr::new("0")), 5), 0);
        assert_eq!(cap_bytes(Some(OsStr::new("18446744073709551615")), 5), u64::MAX);
    }

    #[test]
    fn the_defaults_are_generous() {
        assert!(DEFAULT_SHADER_CACHE_MB >= 1024);
        assert!(DEFAULT_PIPELINE_CACHE_MB >= 2048);
    }

    #[test]
    fn plan_takes_the_oldest_until_under_budget() {
        let entries = [entry("a", 4, 10), entry("b", 4, 20), entry("c", 4, 30)];
        let future = at(1_000);
        assert_eq!(plan(&entries, 8, future, &never), [PathBuf::from("a")]);
        assert_eq!(
            plan(&entries, 4, future, &never),
            [PathBuf::from("a"), PathBuf::from("b")]
        );
        assert_eq!(plan(&entries, 0, future, &never).len(), 3);
    }

    #[test]
    fn plan_does_nothing_under_budget() {
        let entries = [entry("a", 4, 10), entry("b", 4, 20)];
        assert!(plan(&entries, 8, at(1_000), &never).is_empty());
        assert!(plan(&entries, 100, at(1_000), &never).is_empty());
    }

    #[test]
    fn plan_keeps_what_this_run_wrote() {
        // The run started at 25: a and b are older, c is this run's.
        let entries = [entry("a", 4, 10), entry("b", 4, 20), entry("c", 4, 30)];
        assert_eq!(
            plan(&entries, 0, at(25), &never),
            [PathBuf::from("a"), PathBuf::from("b")],
            "c survives however over budget the folder is"
        );
        assert!(plan(&entries, 0, at(0), &never).is_empty(), "nothing predates the epoch");
    }

    #[test]
    fn plan_never_takes_an_entry_in_use() {
        let entries = [entry("a", 4, 10), entry("b", 4, 20), entry("c", 4, 30)];
        let in_use = |p: &Path| p == Path::new("a");
        assert_eq!(
            plan(&entries, 0, at(1_000), &in_use),
            [PathBuf::from("b"), PathBuf::from("c")]
        );
    }

    #[test]
    fn plan_takes_oldest_first_across_equal_times_by_path() {
        let entries = [entry("b", 4, 10), entry("a", 4, 10), entry("c", 4, 10)];
        assert_eq!(
            plan(&entries, 4, at(1_000), &never),
            [PathBuf::from("a"), PathBuf::from("b")]
        );
    }

    /// Writes `bytes` at `path` and stamps it `modified` (the tests order
    /// entries by time without waiting).
    fn write_at(path: &Path, bytes: &[u8], modified: SystemTime) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_modified(modified)
    }

    /// Total bytes below `dir`.
    fn size(dir: &Path) -> u64 {
        collect(dir).unwrap().iter().map(|e| e.len).sum()
    }

    /// A fresh folder outside the source tree, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("larp-prune-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_directory_is_pruned_to_its_budget_newest_kept() -> io::Result<()> {
        let scratch = Scratch::new("budget");
        let root = &scratch.0;
        // Shard folders, as the content-addressed cache makes them; `aa` keeps
        // one entry after the prune, `bb` loses its only one.
        write_at(&root.join("aa").join("old"), &[0u8; 40], at(10))?;
        write_at(&root.join("aa").join("keep"), &[0u8; 40], at(25))?;
        write_at(&root.join("bb").join("middle"), &[0u8; 40], at(20))?;
        write_at(&root.join("cc").join("newest"), &[0u8; 40], at(30))?;
        assert_eq!(size(root), 160);

        let done = prune(root, 80, at(1_000), &never)?;
        assert_eq!(done.before, 160);
        assert_eq!(done.after, 80);
        assert_eq!(done.removed, 2);
        assert_eq!(done.kept, 2);
        assert!(!root.join("aa").join("old").exists(), "the oldest goes");
        assert!(root.join("aa").join("keep").exists(), "a shard folder with entries stays");
        assert!(!root.join("bb").exists(), "a shard folder pruned empty is gone");
        assert!(root.join("cc").join("newest").exists());
        assert_eq!(size(root), 80);
        Ok(())
    }

    #[test]
    fn a_pruned_empty_shard_folder_is_removed() -> io::Result<()> {
        let scratch = Scratch::new("emptydir");
        let root = &scratch.0;
        write_at(&root.join("aa").join("old"), &[0u8; 40], at(10))?;
        write_at(&root.join("bb").join("new"), &[0u8; 40], at(20))?;
        prune(root, 40, at(1_000), &never)?;
        assert!(!root.join("aa").exists(), "the shard folder is empty and gone");
        assert!(root.join("bb").join("new").exists());
        assert!(root.exists(), "the root itself stays");
        Ok(())
    }

    #[test]
    fn what_this_run_wrote_survives_a_tight_budget() -> io::Result<()> {
        let scratch = Scratch::new("thisrun");
        let root = &scratch.0;
        write_at(&root.join("old"), &[0u8; 40], at(10))?;
        write_at(&root.join("new"), &[0u8; 40], at(30))?;
        // The run started after both: both are fair game.
        assert_eq!(prune(root, 0, at(1_000), &never)?.removed, 2);
        write_at(&root.join("old2"), &[0u8; 40], at(10))?;
        write_at(&root.join("new2"), &[0u8; 40], at(30))?;
        // The run started at 20: only old2 may go.
        let done = prune(root, 0, at(20), &never)?;
        assert_eq!(done.removed, 1);
        assert!(root.join("new2").exists());
        assert!(!root.join("old2").exists());
        Ok(())
    }

    #[test]
    fn an_entry_in_use_is_never_removed() -> io::Result<()> {
        let scratch = Scratch::new("inuse");
        let root = &scratch.0;
        write_at(&root.join("held"), &[0u8; 40], at(10))?;
        write_at(&root.join("free"), &[0u8; 40], at(20))?;
        let in_use = |p: &Path| p.ends_with("held");
        let done = prune(root, 0, at(1_000), &in_use)?;
        assert_eq!(done.removed, 1);
        assert!(root.join("held").exists(), "the held entry survives");
        assert!(!root.join("free").exists());
        Ok(())
    }

    #[test]
    fn a_missing_directory_prunes_to_nothing() -> io::Result<()> {
        let scratch = Scratch::new("missing");
        let done = prune(&scratch.0.join("not-there"), 0, at(1_000), &never)?;
        assert_eq!(done, Pruned::default());
        Ok(())
    }
}
