//! `larp_shader::corpus`: one verdict per DXIL module of a dump directory,
//! instead of a panic on the first bad one.
//!
//! The check is a stub here: a real run needs `dxil.dll`, which the
//! `LARP_DXIL_CORPUS` test at the bottom loads when asked. These tests never
//! touch the network, the game or a GPU.

use std::path::{Path, PathBuf};

use larp_shader::corpus::{self, Outcome, Summary};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus")
}

/// Stands in for `dxil.dll`: modules whose text starts with `GOOD` pass.
fn check(_path: &Path, bytes: &[u8]) -> Result<(), String> {
    match bytes.strip_prefix(b"GOOD") {
        Some(_) => Ok(()),
        None => Err(format!(
            "rejected: {}",
            String::from_utf8_lossy(bytes).trim()
        )),
    }
}

#[test]
fn every_module_of_a_dump_dir_gets_a_verdict() {
    let dir = fixture_dir();
    let results = corpus::validate_dir(&dir, check).expect("read fixture dir");

    // Recursive, module extensions only (`.dxil`/`.cdxil`), sorted by path:
    // alpha.dxil, beta.dxil, nested/gamma.cdxil; notes.txt is not a module.
    let names: Vec<String> = results
        .iter()
        .map(|r| {
            r.path
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(names, ["alpha.dxil", "beta.dxil", "nested/gamma.cdxil"]);

    assert_eq!(results[0].outcome, Outcome::Pass);
    assert_eq!(
        results[1].outcome,
        Outcome::Fail("rejected: BAD beta module".into())
    );
    assert_eq!(results[2].outcome, Outcome::Pass);

    let summary = Summary::of(&results);
    assert_eq!(
        summary,
        Summary {
            modules: 3,
            passed: 2,
            failed: 1
        }
    );

    // The failure tally keeps the reason and one example path per reason.
    let failures = corpus::failures_by_reason(&results);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "rejected: BAD beta module");
    assert_eq!(failures[0].1, 1);
    assert!(failures[0].2.ends_with("beta.dxil"));
}

#[test]
fn an_unreadable_module_is_a_failure_with_its_reason() {
    // A directory named like a module: discovery takes it, the read fails.
    let dir = std::env::temp_dir().join(format!("larp-corpus-{}", std::process::id()));
    let weird = dir.join("pretend.dxil");
    std::fs::create_dir_all(&weird).unwrap();
    let results = corpus::validate_dir(&dir, |_, _| Ok(())).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(results.len(), 1);
    assert!(
        matches!(&results[0].outcome, Outcome::Fail(why) if why.contains("read")),
        "{:?}",
        results[0].outcome
    );
}

/// Real validation over a dump of DXIL modules:
///
/// ```text
/// $env:LARP_DXIL_CORPUS = "C:\path\to\dxil-dumps"
/// cargo test -p larp-shader --test corpus_harness real_dump -- --nocapture
/// ```
///
/// `LARP_DXIL` picks the validator DLL (else `Validator::default_path`).
/// Skipped, with a note, when `LARP_DXIL_CORPUS` is unset: normal runs are
/// unchanged.
#[test]
fn real_dump() {
    let Some(dir) = std::env::var_os("LARP_DXIL_CORPUS") else {
        eprintln!("LARP_DXIL_CORPUS unset: skipping dxil.dll corpus validation");
        return;
    };
    let dir = PathBuf::from(dir);
    let dll = std::env::var_os("LARP_DXIL").map(PathBuf::from);
    let results = corpus::validate_dxil_dir(&dir, dll.as_deref()).expect("load dxil.dll");
    let summary = Summary::of(&results);
    eprintln!("{}: {summary:?}", dir.display());
    for (why, count, example) in corpus::failures_by_reason(&results) {
        eprintln!("  {count:>6}x  [{}]  {why}", example.display());
    }
    assert!(summary.modules > 0, "no DXIL modules under {}", dir.display());
    assert_eq!(summary.failed, 0, "{} modules rejected", summary.failed);
}
