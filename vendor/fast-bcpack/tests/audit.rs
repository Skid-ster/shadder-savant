// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Authored audit regressions; no game bytes or external decoder tables.

use fast_bcpack::{bc1, bc7, bcn, encode, format::Mode, rans};

fn stream(mode: Mode, rows: Vec<Vec<u16>>) -> Vec<u8> {
    let lanes = rows
        .into_iter()
        .map(|symbols| {
            vec![encode::Fragment {
                symbols,
                q: 0,
                z: 0,
            }]
        })
        .collect::<Vec<_>>();
    encode::encode_lanes(mode.alphabet_bits(), &lanes).unwrap()
}
fn rows(mode: Mode, blocks: usize) -> Vec<Vec<u16>> {
    vec![vec![0; blocks * mode.symbols_per_block()]; mode.alphabet_bits().len()]
}
fn window() -> bc1::Window {
    bc1::Window {
        slots: [[0; 6]; 256],
        fitted: [true; 256],
    }
}
fn quads() -> bc1::QuadTable {
    bc1::QuadTable::from_codes([[0; 4]; 256])
}
fn history() -> bc1::IndexHistory {
    let mut h = bc1::IndexHistory::empty();
    h.known = [true; 256];
    h
}
fn bcn_tables(mode: Mode) -> bcn::Tables {
    let mut t = bcn::Tables::empty(bcn::Layout::of(mode).unwrap());
    t.pairs = bcn::PairTable::from_pairs([[0; 2]; 64]);
    t.quads = bcn::QuadTable::from_quads([[0; 4]; 256]);
    t
}
fn bc7_tables() -> bc7::Tables {
    let mut t = bc7::Tables::empty();
    t.control[0] = Some(bc7::Control {
        mode: 6,
        ..Default::default()
    });
    t
}

#[test]
fn exact_block_sizes_are_required() {
    for mode in [Mode::Bc3, Mode::Bc4, Mode::Bc5] {
        let t = bcn_tables(mode);
        let raw = stream(mode, rows(mode, 1));
        for len in [0, 1, mode.block_bytes() - 1, mode.block_bytes() + 1, 24] {
            if len.is_multiple_of(mode.block_bytes()) && len != 0 {
                continue;
            }
            assert!(
                bcn::decode_symbols(mode, &raw, len).is_err(),
                "{} size {len}",
                mode.name()
            );
            assert!(bcn::decode(&raw, len, &t).is_err());
        }
    }
    let raw = stream(Mode::Bc7, rows(Mode::Bc7, 1));
    for len in [0, 1, 8, 15, 17, 24] {
        assert!(bc7::decode_symbols(&raw, len).is_err(), "BC7 size {len}");
        assert!(bc7::decode(&raw, len, &bc7_tables()).is_err());
    }
    assert!(bcn::decode_symbols(Mode::Bc1, &stream(Mode::Bc1, rows(Mode::Bc1, 1)), 8).is_err());
}

#[test]
fn high_level_decoders_refuse_unknown_tables_and_controls() {
    let mut s = rows(Mode::Bc1, 1);
    s[0][0] = 1;
    let mut w = window();
    w.fitted = [false; 256];
    assert!(bc1::decode(&stream(Mode::Bc1, s.clone()), 1, &w, &quads(), &history()).is_err());
    let mut t = fast_bcpack::Tables::parse(&encode::synthetic_tables(1)).unwrap();
    t.window = w;
    assert!(fast_bcpack::decode_chunk(Mode::Bc1, &stream(Mode::Bc1, s), 1, &t).is_err());
    let mut s = rows(Mode::Bc1, 1);
    s[1][0] = 1;
    assert!(bc1::decode(
        &stream(Mode::Bc1, s),
        1,
        &window(),
        &quads(),
        &bc1::IndexHistory::empty()
    )
    .is_err());
    for mode in [Mode::Bc3, Mode::Bc4, Mode::Bc5] {
        let raw = stream(mode, rows(mode, 1));
        assert!(bcn::decode(
            &raw,
            mode.block_bytes(),
            &bcn::Tables::empty(bcn::Layout::of(mode).unwrap())
        )
        .is_err());
    }
    let raw = stream(Mode::Bc7, rows(Mode::Bc7, 1));
    assert!(bc7::decode(&raw, 16, &bc7::Tables::empty()).is_err());
}

#[test]
fn reserved_bc7_control_bit_is_not_ignored() {
    let mut s = rows(Mode::Bc7, 1);
    s[15][1] = 16;
    assert!(bc7::decode(&stream(Mode::Bc7, s), 16, &bc7_tables()).is_err());
}

#[test]
fn bc1_unknown_endpoint_and_index_chains_are_independent() {
    let mut s = rows(Mode::Bc1, 4);
    // Only block 0's endpoint is unknown. Block 1's endpoint is independent,
    // block 2 reads only block 0's known index state; block 3 reads block 1's endpoint.
    s[0][0] = 1;
    let (d, x) = fast_bcpack::format::reference_codes(0, 2);
    s[0][2] = d as u16;
    s[1][2] = x as u16;
    let (d, x) = fast_bcpack::format::reference_codes(2, 0);
    s[0][3] = d as u16;
    s[1][3] = x as u16;
    let l = bc1::decode_symbols(&stream(Mode::Bc1, s), 4).unwrap();
    let mut w = window();
    w.fitted[1] = false;
    assert_eq!(
        bc1::assemble(&l, &w, &quads(), &history()).unfitted_blocks,
        1
    );
}

#[test]
fn flushed_entropy_fragments_must_converge() {
    let mut raw = vec![0x10, 3, 0, 0, 0, 0]; // A non-converging empty fragment, then a valid one.
    raw.extend(
        encode::encode_fragment(
            7,
            &encode::Fragment {
                symbols: vec![0],
                q: 0,
                z: 0,
            },
        )
        .unwrap(),
    );
    assert!(rans::decode_lanes_fast(&raw, &[7], 1).is_err());
    let mut src = rans::SliceSource { data: &raw, pos: 0 };
    assert!(rans::decode_lanes(&mut src, &[7], 1, raw.len()).is_err());
}

#[test]
fn missing_bc1_quadrants_refuse_and_propagate_only_indices() {
    let mut q = quads();
    for rank in [229, 235, 247, 248] {
        q.known[rank] = false;
        let mut s = rows(Mode::Bc1, 3);
        s[8][0] = rank as u16;
        // Block 1 refers only to block 0's index, block 2 only to its endpoint.
        let (d, x) = fast_bcpack::format::reference_codes(0, 1);
        s[0][1] = d as u16;
        s[1][1] = x as u16;
        let (d, x) = fast_bcpack::format::reference_codes(2, 0);
        s[0][2] = d as u16;
        s[1][2] = x as u16;
        let raw = stream(Mode::Bc1, s);
        let lanes = bc1::decode_symbols(&raw, 3).unwrap();
        assert_eq!(
            bc1::assemble(&lanes, &window(), &q, &history()).unfitted_blocks,
            2
        );
        assert!(bc1::decode(&raw, 3, &window(), &q, &history()).is_err());
        // A caller-authored known table remains usable; no global rank blacklist.
        assert!(bc1::decode(&raw, 3, &window(), &quads(), &history()).is_ok());
    }
}
