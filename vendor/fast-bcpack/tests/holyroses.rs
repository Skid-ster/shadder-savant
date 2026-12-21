// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Synthetic streams by HolyRoses (`tests/holyroses/LICENSE`).
//! `cases.txt` has a line for each: name, blocks, SHA-256 of the symbols (lane
//! by lane, little-endian u16) and SHA-256 of the blocks the GDK decoder wrote.
//! The blocks themselves stay out: they hold parts of the format's tables.

use fast_bcpack::{decode, format::Mode, rans, Tables};
use sha2::{Digest, Sha256};

struct Case {
    name: &'static str,
    mode: Mode,
    stream: Vec<u8>,
    blocks: usize,
    symbols: &'static str,
    output: &'static str,
}

fn cases() -> Vec<Case> {
    let cases: Vec<Case> = include_str!("holyroses/cases.txt")
        .lines()
        .map(|line| {
            let mut fields = line.split(':');
            let mut next = || fields.next().expect(line);
            let name = next();
            let path = format!(
                "{}/tests/holyroses/{name}.bcpack",
                env!("CARGO_MANIFEST_DIR")
            );
            Case {
                name,
                mode: Mode::from_name(name.split('-').next().unwrap()).expect(name),
                stream: std::fs::read(path).expect(name),
                blocks: next().parse().expect(name),
                symbols: next(),
                output: next(),
            }
        })
        .collect();
    assert_eq!(cases.len(), 48);
    cases
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn every_lane_decoder_reads_the_authored_symbols() {
    for c in cases() {
        let bits = c.mode.alphabet_bits();
        let target = c.blocks * c.mode.symbols_per_block();
        let mut source = rans::SliceSource {
            data: &c.stream,
            pos: 0,
        };
        for (decoder, lanes) in [
            (
                "reference",
                rans::decode_lanes(&mut source, bits, target, c.stream.len()),
            ),
            ("scalar", rans::decode_lanes_fast(&c.stream, bits, target)),
            ("simd", rans::decode_lanes_simd(&c.stream, bits, target)),
        ] {
            let lanes = lanes.unwrap_or_else(|e| panic!("{} {decoder}: {e}", c.name));
            let symbols: Vec<u8> = lanes.symbols.iter().flat_map(|s| s.to_le_bytes()).collect();
            assert_eq!(sha256(&symbols), c.symbols, "{} {decoder}", c.name);
            assert_eq!(lanes.consumed, c.stream.len(), "{} {decoder}", c.name);
        }
    }
}

#[test]
#[ignore = "needs the format's tables: set BCPACK_TABLES to a port's bcpack-tables.bin"]
fn blocks_match_the_gdk_decoder() {
    let path = std::env::var_os("BCPACK_TABLES").expect("BCPACK_TABLES is not set");
    let tables = Tables::parse(&std::fs::read(path).unwrap()).unwrap();
    for c in cases() {
        let mut blocks = vec![0; c.blocks * c.mode.block_bytes()];
        decode(c.mode.codec() / 4, &c.stream, &mut blocks, &tables)
            .unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(sha256(&blocks), c.output, "{}", c.name);
    }
}
