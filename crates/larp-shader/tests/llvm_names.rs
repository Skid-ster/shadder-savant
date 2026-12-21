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

/// Two LLVM corpus generations name the legacy VALU ops differently: the old
/// `gfx10_*.txt` files use Mesa's `v_mac_legacy_f32`/`v_mad_legacy_f32`, the
/// newer `gfx1030_new.txt` and AMD's ISA use `v_fmac_legacy_f32`/`v_fma_legacy_f32`.
/// They are the same opcodes, so compare them as aliases.
fn canonical(name: &str) -> &str {
    match name {
        "v_mac_legacy_f32" => "v_fmac_legacy_f32",
        "v_mad_legacy_f32" => "v_fma_legacy_f32",
        _ => name,
    }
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
                            let want_name = canonical(mnemonic(&want));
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
    assert_eq!(unnamed, 0, "every corpus encoding must be named");
}

/// MIMG of `op`, two dwords (no NSA extras), then `s_endpgm`.
fn mimg(op: u16) -> Vec<u8> {
    let w0 = 0xF000_0000u32 | (u32::from(op & 0x7F) << 18) | (u32::from(op >> 7) & 1);
    [w0, 0, 0xBF81_0000].iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// VOP2 of `op`, one dword, then `s_endpgm`.
fn vop2(op: u32) -> Vec<u8> {
    [(op << 25) | (1 << 9) | 0x100, 0xBF81_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

/// VOP3 of `op`, two dwords, then `s_endpgm`.
fn vop3(op: u32) -> Vec<u8> {
    [(0x35 << 26) | (op << 16), 0, 0xBF81_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

/// VOP3P of `op`, two dwords, then `s_endpgm`.
fn vop3p(op: u32) -> Vec<u8> {
    [(0x33 << 26) | (op << 16), 0, 0xBF81_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

fn first_name(code: &[u8]) -> Option<&'static str> {
    larp_shader::gfx10::decode(code).unwrap()[0].name()
}

/// The RDNA2 ISA names every opcode; the table must have the same names
/// (rdna2-dis `generated.rs`, from AMD's machine-readable ISA XML).
#[test]
fn opcode_tables_match_the_amd_isa() {
    // MIMG forms absent from Mesa's aco_opcodes.py.
    const MIMG: &[(u16, &str)] = &[
        (0x042, "image_load_by2"),
        (0x043, "image_load_by4"),
        (0x04a, "image_load_mip_by2"),
        (0x04b, "image_load_mip_by4"),
        (0x052, "image_store_by2"),
        (0x053, "image_store_by4"),
        (0x05a, "image_store_mip_by2"),
        (0x05b, "image_store_mip_by4"),
        (0x061, "image_gather4h"),
        (0x062, "image_gather4h_pck"),
        (0x063, "image_gather8h_pck"),
        (0x070, "image_load_pck2"),
        (0x071, "image_load_pck4"),
        (0x073, "image_load_mip_pck2"),
        (0x074, "image_load_mip_pck4"),
        (0x076, "image_store_pck2"),
        (0x077, "image_store_pck4"),
        (0x079, "image_store_mip_pck2"),
        (0x07a, "image_store_mip_pck4"),
        (0x0e8, "image_sample_cd_g16"),
        (0x0e9, "image_sample_cd_cl_g16"),
        (0x0ea, "image_sample_c_cd_g16"),
        (0x0eb, "image_sample_c_cd_cl_g16"),
        (0x0ec, "image_sample_cd_o_g16"),
        (0x0ed, "image_sample_cd_cl_o_g16"),
        (0x0ee, "image_sample_c_cd_o_g16"),
        (0x0ef, "image_sample_c_cd_cl_o_g16"),
    ];
    for &(op, want) in MIMG {
        assert_eq!(first_name(&mimg(op)), Some(want), "MIMG {op:#05x}");
    }
    assert_eq!(first_name(&vop3p(0x18)), Some("v_dot8_i32_i4"));
    // Mesa's names for the legacy multiply-accumulate ops differ from AMD's.
    assert_eq!(first_name(&vop2(0x06)), Some("v_fmac_legacy_f32"));
    assert_eq!(first_name(&vop3(0x140)), Some("v_fma_legacy_f32"));
    // The VOP3 encoding of a VOP2 op resolves through the VOP2 table.
    assert_eq!(first_name(&vop3(0x106)), Some("v_fmac_legacy_f32"));
    // VINTERP is VOP3 opcodes 0x200-0x202 (AMD ISA), named by the VINTRP table.
    for (op, want) in [
        (0x200, "v_interp_p1_f32"),
        (0x201, "v_interp_p2_f32"),
        (0x202, "v_interp_mov_f32"),
    ] {
        assert_eq!(first_name(&vop3(op)), Some(want), "VINTERP VOP3 {op:#05x}");
    }
}

/// Address dwords of the g16 sample forms, counted from LLVM's operand text:
/// the 16-bit derivatives share one dword per pair.
#[test]
fn g16_sample_addresses_pack_derivatives() {
    // (encoding words from gfx10_mimg.txt, LLVM's address register count)
    const CASES: &[(&[u32], usize)] = &[
        (&[0xf1a0_0f0b, 0x0040_0000, 0x0005_0402], 4), // sample_cd_g16 2D
        (&[0xf1a0_0f01, 0x0040_0000], 2),              // sample_cd_g16 1D
        (&[0xf1ac_0f0d, 0x0040_0000, 0x0605_0301, 0x0000_0007], 6), // sample_c_cd_cl_g16 2D
        (&[0xf184_021a, 0x0021_4020, 0x0000_2221], 3), // gather4h CUBE
    ];
    for &(words, want) in CASES {
        let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        code.extend_from_slice(&0xBF81_0000u32.to_le_bytes());
        let inst = &larp_shader::gfx10::decode(&code).unwrap()[0];
        let larp_shader::gfx10::Fields::Image { addr, data, .. } = inst.fields(false) else {
            panic!("{:?} is not an image op", inst.name())
        };
        let dwords: u8 = addr
            .iter()
            .map(|o| match o {
                larp_shader::gfx10::Operand::Vector { dwords, .. } => *dwords,
                _ => 1,
            })
            .sum();
        assert_eq!(
            usize::from(dwords),
            want,
            "{} address",
            inst.name().unwrap()
        );
        if inst.name() == Some("image_gather4h") {
            let larp_shader::gfx10::Operand::Vector { dwords, .. } = data else {
                panic!("gather4h data is a vector range")
            };
            assert_eq!(dwords, 4, "gather4h returns four dwords");
        }
    }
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
