// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
use fast_bcpack::{
    bc2::{self, Dictionary, Rank},
    encode::{self, Fragment},
    format::{self, Mode, BC2_ALPHABET_BITS},
    Tables,
};

fn tables(rank: &Rank, dictionary: &Dictionary) -> Result<Tables, fast_bcpack::Error> {
    Tables::parse(&encode::synthetic_tables(1))?.with_bc2(rank, dictionary)
}

fn set(lanes: &mut [Vec<u16>], b: usize, l: usize, k: usize, v: u16) {
    lanes[l][2 * b + k] = v;
}

fn refs(lanes: &mut [Vec<u16>], b: usize, endpoint: usize, index: usize) {
    let (d, x) = format::reference_codes(endpoint, index);
    for (l, v) in [(0, d), (1, x)] {
        let (e, o) = format::deinterleave(v);
        set(lanes, b, l, 0, e);
        set(lanes, b, l, 1, o);
    }
}

#[test]
fn alpha_follows_the_endpoint_reference_and_indices_their_own() {
    let mut rank = [[0; 4]; 256];
    rank[5] = [1, 2, 3, 0];
    let mut dictionary: Dictionary = [([0; 16], [0; 6], [0; 16]); 255];
    dictionary[0] = ([15; 16], [1, 2, 3, 4, 5, 6], [1; 16]);
    let t = tables(&rank, &dictionary).unwrap();

    let mut lanes = vec![vec![0u16; 4]; 15];
    refs(&mut lanes, 0, 1, 0);
    set(&mut lanes, 0, 2, 0, format::zigzag(1)); // pixel 0's alpha
    set(&mut lanes, 0, 10, 0, format::zigzag(-1)); // R0
    set(&mut lanes, 0, 11, 1, format::zigzag(2)); // G1
    set(&mut lanes, 0, 13, 0, 5); // top-left quadrant
    refs(&mut lanes, 1, 1, 2);
    let frags: Vec<_> = lanes
        .iter()
        .map(|s| {
            vec![Fragment {
                symbols: s.clone(),
                q: 7,
                z: 0,
            }]
        })
        .collect();
    let stream = encode::encode_lanes(&BC2_ALPHABET_BITS, &frags).unwrap();

    let block = |alpha: u64, c0: u16, c1: u16, codes: u32| {
        [
            &alpha.to_le_bytes()[..],
            &c0.to_le_bytes(),
            &c1.to_le_bytes(),
            &codes.to_le_bytes(),
        ]
        .concat()
    };
    let (c0, c1) = (2 << 5 | 3, 4 << 11 | 7 << 5 | 6);
    let want = [
        block(0x7777_7777_7777_7778, c0, c1, 2 | 3 << 2 | 1 << 8),
        block(0x7777_7777_7777_7778, c0, c1, 0xaaaa_aaaa),
    ]
    .concat();
    let out = fast_bcpack::decode_chunk(Mode::Bc2, &stream, 2, &t).unwrap();
    assert_eq!(out.blocks, want);
    assert_eq!(out.dictionary_refs, 2);
    let symbols = Mode::Bc2.decode_symbols(&stream, 2).unwrap();
    assert_eq!(
        bc2::assemble(&symbols, t.bc2.as_ref().unwrap()).blocks,
        want
    );
}

#[test]
fn tables_out_of_range_are_refused() {
    let rank = [[0; 4]; 256];
    let dictionary: Dictionary = [([0; 16], [0; 6], [0; 16]); 255];
    assert!(tables(&rank, &dictionary).is_ok());
    let mut bad = rank;
    bad[255][3] = 4;
    assert!(tables(&bad, &dictionary).is_err());
    for (field, value) in [(0, 16), (16, 32), (17, 64), (21, 32), (22, 4)] {
        for (v, ok) in [(value - 1, true), (value, false)] {
            let mut d = dictionary;
            let e = &mut d[254];
            match field {
                0..16 => e.0[field] = v,
                16..22 => e.1[field - 16] = v,
                _ => e.2[field - 22] = v,
            }
            assert_eq!(tables(&rank, &d).is_ok(), ok, "field {field} = {v}");
        }
    }
}

#[test]
fn decoding_without_bc2_tables_is_an_error() {
    let t = Tables::parse(&encode::synthetic_tables(1)).unwrap();
    let (stream, _) = encode::synthetic(Mode::Bc2, 1, 4, 64, &encode::tables(1));
    let mut out = [0; 64];
    assert!(fast_bcpack::decode(2, &stream, &mut out, &t).is_err());
    fast_bcpack::decode(2, &stream, &mut out, &encode::tables(1)).unwrap();
}
