//! Corpus-wide validation of DXIL modules.
//!
//! A dump is a directory of DXIL modules (what `diagnose dxil` writes, or a
//! title dump of `.cdxil` parts already translated to DXIL). [`validate_dir`]
//! walks it and keeps one verdict per module instead of stopping at the
//! first bad one, so a run over thousands of shaders ends with a tally of
//! reasons ([`failures_by_reason`]) rather than a single panic.
//!
//! The check itself is a parameter: [`validate_dxil_dir`] passes `dxil.dll`'s
//! validator ([`crate::emit::validator`]), tests pass a stub. Normal game runs
//! call none of this; it is offline tooling.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// File extensions treated as DXIL modules, case-insensitively.
pub const MODULE_EXTENSIONS: &[&str] = &["dxil", "cdxil"];

/// What a module's check said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The check accepted the module.
    Pass,
    /// The check rejected it, with its reason.
    Fail(String),
}

/// One module of a corpus and the check's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleResult {
    pub path: PathBuf,
    pub outcome: Outcome,
}

impl ModuleResult {
    pub fn passed(&self) -> bool {
        matches!(self.outcome, Outcome::Pass)
    }

    /// The rejection reason, for a failed module.
    pub fn reason(&self) -> Option<&str> {
        match &self.outcome {
            Outcome::Pass => None,
            Outcome::Fail(why) => Some(why),
        }
    }
}

/// Counts over a corpus run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub modules: usize,
    pub passed: usize,
    pub failed: usize,
}

impl Summary {
    pub fn of(results: &[ModuleResult]) -> Self {
        let passed = results.iter().filter(|r| r.passed()).count();
        Self {
            modules: results.len(),
            passed,
            failed: results.len() - passed,
        }
    }
}

fn is_module(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        MODULE_EXTENSIONS
            .iter()
            .any(|module| ext.eq_ignore_ascii_case(module))
    })
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if is_module(&path) {
            // By name, even if it is a directory: it is then reported as a
            // read failure rather than silently skipped.
            out.push(path);
        } else if path.is_dir() {
            walk(&path, out)?;
        }
    }
    Ok(())
}

/// Every DXIL module under `dir`, recursively, sorted by path.
pub fn modules(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk(dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Checks every module under `dir` with `check`, keeping every verdict.
///
/// A module that cannot be read is a [`Outcome::Fail`] with the read error,
/// not an aborted run. `check` gets the module's path and bytes; it may do
/// anything, including translating a console program before validating it.
pub fn validate_dir(
    dir: &Path,
    mut check: impl FnMut(&Path, &[u8]) -> Result<(), String>,
) -> io::Result<Vec<ModuleResult>> {
    let mut results = Vec::new();
    for path in modules(dir)? {
        let outcome = match std::fs::read(&path) {
            Ok(bytes) => match check(&path, &bytes) {
                Ok(()) => Outcome::Pass,
                Err(why) => Outcome::Fail(why),
            },
            Err(e) => Outcome::Fail(format!("read: {e}")),
        };
        results.push(ModuleResult { path, outcome });
    }
    Ok(results)
}

/// Checks every module under `dir` with `dxil.dll`'s validator, loaded once
/// for the whole run (`validator` is the DLL path, else
/// [`crate::emit::validator::Validator::default_path`]).
///
/// The modules must already be DXIL containers: a console `.cdxil` program
/// has to be translated first, which a caller does with [`validate_dir`] and
/// its own check.
pub fn validate_dxil_dir(
    dir: &Path,
    validator: Option<&Path>,
) -> Result<Vec<ModuleResult>, String> {
    let mut validator = crate::emit::validator::Validator::load(validator)?;
    validate_dir(dir, |_path, bytes| {
        // The validator signs the container in place; keep the file as it is.
        let mut container = bytes.to_vec();
        validator.validate(&mut container)
    })
    .map_err(|e| format!("{}: {e}", dir.display()))
}

/// The failures grouped by reason, most common first, each with its count
/// and one example module. Mirror of the upstream corpus tally.
pub fn failures_by_reason(results: &[ModuleResult]) -> Vec<(String, usize, PathBuf)> {
    let mut tally: BTreeMap<&str, (usize, &Path)> = BTreeMap::new();
    for result in results {
        let Some(why) = result.reason() else { continue };
        let entry = tally.entry(why).or_insert((0, &result.path));
        entry.0 += 1;
    }
    let mut out: Vec<(String, usize, PathBuf)> = tally
        .into_iter()
        .map(|(why, (count, example))| (why.to_owned(), count, example.to_path_buf()))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_extensions_are_case_insensitive_and_nothing_else_is_a_module() {
        assert!(is_module(Path::new("a.dxil")));
        assert!(is_module(Path::new("a.CDXIL")));
        assert!(!is_module(Path::new("a.txt")));
        assert!(!is_module(Path::new("dxil")));
    }

    #[test]
    fn a_summary_counts_passes_and_failures() {
        let results = [
            ModuleResult {
                path: PathBuf::from("a.dxil"),
                outcome: Outcome::Pass,
            },
            ModuleResult {
                path: PathBuf::from("b.dxil"),
                outcome: Outcome::Fail("bad".into()),
            },
            ModuleResult {
                path: PathBuf::from("c.dxil"),
                outcome: Outcome::Fail("bad".into()),
            },
        ];
        assert_eq!(
            Summary::of(&results),
            Summary {
                modules: 3,
                passed: 1,
                failed: 2
            }
        );
        let failures = failures_by_reason(&results);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, "bad");
        assert_eq!(failures[0].1, 2);
        assert_eq!(failures[0].2, PathBuf::from("b.dxil"));
    }
}
