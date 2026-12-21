//! Decode conformance against LLVM's generated GFX10 disassembly corpus
//! (`llvm-mc -triple=amdgpu10.10 -disassemble`, the `gfx10_*.txt` files in
//! ProjectReCity's `ports/xcl/tests/data/llvm-amdgpu`).
//!
//! Every encoding in the corpus is a valid GFX10 instruction, so SHADDER's
//! control-flow decoder must accept each one and reach `s_endpgm`-free code
//! without a decode error. The mnemonic (the first token, with LLVM's
//! `_e32`/`_e64`/`_dpp`/`_sdwa` suffix removed) is then compared with
//! `Instruction::name`, which measures the opcode tables.
//!
//! This file is an experiment, not part of the tree; run with
//! `cargo test -p larp-shader --test llvm_names -j 2 -- --nocapture`.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The corpus: `$LLVM_AMDGPU_DIR`, or the local checkout.
fn corpus_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LLVM_AMDGPU_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(
        r"C:\Users\jayzachar\AppData\Local\Temp\opencode\forks\ProjectReCity\ports\xcl\tests\data\llvm-amdgpu",
    )
}

/// `(encoding bytes, expected text)` pairs of one corpus file.
fn cases(text: &str) -> Vec<(Vec<u8>, String)> {
    let mut out = Vec::new();
    let mut pending: Option<Vec<u8>> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("0x") {
            let bytes: Vec<u8> = line
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|b| !b.is_empty())
                .filter_map(|b| u8::from_str_radix(b.trim_start_matches("0x"), 16).ok())
                .collect();
            pending = Some(bytes);
            continue;
        }
        if let Some(rest) = line.strip_prefix("# GFX10:") {
            if let Some(bytes) = pending.take() {
                let text = rest.split(';').next().unwrap_or("").trim();
                out.push((bytes, text.to_string()));
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            pending = None;
        }
    }
    out
}

/// LLVM's mnemonic without the encoding-form suffix.
fn mnemonic(text: &str) -> &str {
    let first = text.split_whitespace().next().unwrap_or("");
    for suffix in ["_e32", "_e64", "_dpp", "_sdwa"] {
        if let Some(stem) = first.strip_suffix(suffix) {
            return stem;
        }
    }
    first
}

#[test]
fn llvm_gfx10_corpus_decodes_and_is_named() {
    let dir = corpus_dir();
    assert!(dir.is_dir(), "corpus dir {dir:?} missing");
    let mut files = 0;
    let mut total = 0;
    let mut decode_errors = 0;
    let mut branch_outside = 0;
    let mut unnamed = 0;
    let mut wrong: BTreeMap<String, (String, u32)> = BTreeMap::new();
    let mut unnamed_by: BTreeMap<String, u32> = BTreeMap::new();
    let mut samples = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") || !path.file_name().unwrap().to_string_lossy().starts_with("gfx10") {
            continue;
        }
        files += 1;
        let text = std::fs::read_to_string(&path).unwrap();
        for (bytes, want) in cases(&text) {
            if want.starts_with('.') || want.is_empty() {
                continue;
            }
            total += 1;
            // The corpus holds one instruction per case, with no terminator;
            // `decode` follows control flow to the end of the code, so close
            // every case with `s_endpgm`.
            let mut code = bytes.clone();
            code.extend_from_slice(&0xBF81_0000u32.to_le_bytes());
            match larp_shader::gfx10::decode(&code) {
                Err(e) => {
                    // A lone branch's target is relative to a whole program,
                    // so it may leave this one-instruction snippet.
                    let is_branch = ["s_branch", "s_cbranch", "s_call", "s_setpc", "s_swappc", "s_rfe"]
                        .iter()
                        .any(|p| want.starts_with(p));
                    if is_branch && e.to_string().contains("outside the code") {
                        branch_outside += 1;
                    } else {
                        decode_errors += 1;
                        if samples.len() < 10 {
                            samples.push(format!("decode error {want:?} ({bytes:02x?}): {e}"));
                        }
                    }
                }
                Ok(list) => {
                    let first = list.first().expect("nonempty code decodes");
                    match first.name() {
                        None => {
                            unnamed += 1;
                            *unnamed_by.entry(mnemonic(&want).to_string()).or_insert(0) += 1;
                            if samples.len() < 10 {
                                samples.push(format!("unnamed {want:?} ({bytes:02x?})"));
                            }
                        }
                        Some(got) => {
                            let want_name = mnemonic(&want);
                            if got != want_name {
                                let entry = wrong.entry(want_name.to_string()).or_insert((got.to_string(), 0));
                                entry.1 += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    let mismatched: u32 = wrong.values().map(|v| v.1).sum();
    println!("\ncorpus: {files} files, {total} encodings");
    println!(
        "decode errors: {decode_errors}, branch targets outside the snippet: {branch_outside}, unnamed: {unnamed}, mnemonic mismatches: {mismatched}"
    );
    for (want, (got, n)) in &wrong {
        println!("  want {want:30} got {got:30} x{n}");
    }
    println!("unnamed by mnemonic:");
    for (want, n) in &unnamed_by {
        println!("  {want:30} x{n}");
    }
    for s in &samples {
        println!("  {s}");
    }
    assert_eq!(decode_errors, 0, "the decoder must accept every valid GFX10 encoding");
}

/// `s_call_b64` is decoded (its target is a branch) but the IR builder
/// refuses it, so any shader with a call fails to translate.
#[test]
fn s_call_is_decoded_but_not_translated() {
    // 0: s_call_b64 s[0:1], 2  (to 12)   4: s_endpgm
    // 8: s_nop 0                         12: s_endpgm
    let words = [0xBB00_0002u32, 0xBF81_0000, 0xBF80_0000, 0xBF81_0000];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let list = larp_shader::gfx10::decode(&code).unwrap();
    assert!(list.iter().any(|i| i.offset == 12), "the call target is decoded: {list:?}");
    let err = larp_shader::ir::build(&code, false, 1).unwrap_err();
    println!("ir::build on s_call_b64: {err}");
    assert!(err.to_string().contains("s_call_b64"), "{err}");
}
