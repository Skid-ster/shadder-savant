// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Authored BC6H fixtures; no game data or proprietary preset constants.
use fast_bcpack::{
    bc6h::{self, State, Tables},
    encode::{self, Fragment},
    format::{self, Mode},
    rans::LaneOutput,
};

fn rows(blocks: usize) -> Vec<Vec<u16>> {
    vec![vec![0; blocks * 2]; 16]
}
fn lanes(s: Vec<Vec<u16>>) -> LaneOutput {
    LaneOutput {
        lanes: 16,
        target: s[0].len(),
        symbols: s.into_iter().flatten().collect(),
        consumed: 0,
        cycles: 0,
        stats: vec![],
    }
}
fn stream(s: Vec<Vec<u16>>) -> Vec<u8> {
    let ls: Vec<_> = s
        .into_iter()
        .map(|symbols| {
            vec![Fragment {
                symbols,
                q: 0,
                z: 0,
            }]
        })
        .collect();
    encode::encode_lanes(Mode::Bc6h.alphabet_bits(), &ls).unwrap()
}
fn refs(s: &mut [Vec<u16>], block: usize, ep: usize, ix: usize) {
    let (d, x) = format::reference_codes(ep, ix);
    for (l, value) in [(0, d), (1, x)] {
        let (e, o) = format::deinterleave(value);
        s[l][2 * block] = e;
        s[l][2 * block + 1] = o;
    }
}
#[test]
fn all_modes_partitions_and_neutral_prediction_pack_to_128_bits() {
    for mode in 0..14 {
        for partition in 0..if mode < 10 { 32 } else { 1 } {
            let mut s = rows(1);
            s[15] = vec![mode, partition];
            let got = bc6h::assemble(&lanes(s), &Tables::empty()).unwrap();
            let neutral = State::default();
            assert_eq!(
                got.blocks,
                bc6h::pack(mode as u8, partition as u8, &neutral).unwrap()
            );
        }
    }
}
#[test]
fn simple_mode_11_has_authored_literal_bits_and_zero_hdr() {
    // A one-region unsigned BC6H zero: prefix 00011, six explicit zero
    // endpoint fields, zero indices. Prediction-domain fields are sign biased.
    let state = State {
        endpoints: [[0x8000; 4]; 3],
        indices: [-8; 16],
    };
    let block = bc6h::pack(10, 0, &state).unwrap();
    let mut expected = [0; 16];
    expected[0] = 3;
    assert_eq!(block, expected);
}
#[test]
fn preset_endpoints_and_indices_are_independent_and_missing_values_refuse() {
    for (ep, ix) in [(1, 0), (0, 1), (255, 0), (0, 255)] {
        let mut s = rows(1);
        s[15][0] = 10;
        refs(&mut s, 0, ep, ix);
        assert!(bc6h::assemble(&lanes(s.clone()), &Tables::empty()).is_err());
        let mut t = Tables::empty();
        if ep != 0 {
            t.endpoints[ep] = Some([[0x8000; 4]; 3]);
        }
        if ix != 0 {
            t.indices[ix] = Some([-8; 16]);
        }
        assert_eq!(bc6h::assemble(&lanes(s), &t).unwrap().dictionary_refs, 1);
    }
}
#[test]
fn full_anchor_precision_is_kept_for_in_chunk_prediction() {
    let mut s = rows(2);
    s[15] = vec![0, 0, 10, 0];
    // In two-region mode 0/partition 0, pixel 15 is a three-bit anchor.
    // Its +1 signed predictor produces code 5; the packed anchor omits bit 2.
    s[14][1] = 8; // odd deinterleave -> zigzag 2 -> +1, aligned to four bits = +2.
    refs(&mut s, 1, 0, 1);
    let got = bc6h::assemble(&lanes(s), &Tables::empty()).unwrap();
    // Pixel 15 is no longer an anchor in single-region mode 10. Re-reading
    // the previous packed block would lose its high predictor bit here.
    let mut expected = State::default();
    expected.indices[15] = 2;
    assert_eq!(&got.blocks[16..], &bc6h::pack(10, 0, &expected).unwrap());
}

#[test]
fn one_region_modes_ignore_the_partition_field() {
    for mode in 10..14 {
        let mut s = rows(1);
        s[15] = vec![mode, 0];
        let want = bc6h::assemble(&lanes(s.clone()), &Tables::empty())
            .unwrap()
            .blocks;
        for partition in 1..32 {
            s[15][1] = partition;
            let got = bc6h::assemble(&lanes(s.clone()), &Tables::empty()).unwrap();
            assert_eq!(got.blocks, want, "mode {mode}, partition {partition}");
        }
    }
}
#[test]
fn malformed_controls_lanes_and_sizes_are_rejected() {
    for control in [(14, 0), (13, 32), (0, 32)] {
        let mut s = rows(1);
        s[15] = vec![control.0, control.1];
        assert!(bc6h::assemble(&lanes(s), &Tables::empty()).is_err());
    }
    let mut s = rows(1);
    s[0][0] = 16;
    assert!(bc6h::assemble(&lanes(s), &Tables::empty()).is_err());
    let raw = stream(rows(1));
    for size in [0, 1, 15, 17, 31] {
        assert!(bc6h::decode(&raw, size, &Tables::empty()).is_err());
    }
    let mut padded = raw.clone();
    padded.extend([0; 16]);
    assert!(bc6h::decode(&padded, 16, &Tables::empty()).is_ok());
    padded.push(1);
    assert_eq!(
        bc6h::decode(&padded, 16, &Tables::empty()).unwrap().blocks,
        bc6h::decode(&raw, 16, &Tables::empty()).unwrap().blocks
    );
    assert!(bc6h::decode(&raw[..raw.len() - 1], 16, &Tables::empty()).is_err());
    let mut bad = lanes(rows(1));
    bad.symbols.pop();
    assert!(bc6h::assemble(&bad, &Tables::empty()).is_err());
    assert!(bc6h::pack(14, 0, &State::default()).is_err());
    assert!(bc6h::pack(10, 1, &State::default()).is_err());
}
#[test]
fn high_level_api_supports_neutral_bc6h_blocks() {
    let raw = stream(rows(1));
    let t = fast_bcpack::Tables::parse(&encode::synthetic_tables(8)).unwrap();
    let out = fast_bcpack::decode_chunk(Mode::Bc6h, &raw, 1, &t).unwrap();
    assert_eq!(out.blocks.len(), 16);
    assert_eq!(out.unfitted_blocks, 0);
    assert_eq!(out.consumed, raw.len());
}
#[test]
fn long_chunks_preserve_separate_histories_across_ring_wraps() {
    let count = 600;
    let mut s = rows(count);
    let mut expected_indices = Vec::new();
    let mut expected = Vec::new();
    for i in 0..count {
        s[15][2 * i] = 10;
        let distance = i.min(255);
        refs(&mut s, i, usize::from(i != 0), distance);
        s[2][2 * i + 1] = 1; // Interleaved endpoint delta = zigzag(+1).
        s[14][2 * i] = 4; // Pixel 12 index delta = zigzag(+1).
        let prior = if distance == 0 {
            0
        } else {
            expected_indices[i - distance]
        };
        let index = ((prior + 1 + 8) & 15) - 8;
        expected_indices.push(index);
        let mut state = State::default();
        state.endpoints[0][0] = ((i + 1) * 64) as u16;
        state.endpoints[0][2] = state.endpoints[0][0];
        state.indices[12] = index;
        expected.extend_from_slice(&bc6h::pack(10, 0, &state).unwrap());
    }
    let raw = stream(s);
    let actual = bc6h::decode(&raw, count * 16, &Tables::empty()).unwrap();
    assert_eq!(actual.blocks, expected);
}

#[test]
fn every_preset_resolves_through_the_public_api() {
    let t = fast_bcpack::Tables::parse(&encode::synthetic_tables(9)).unwrap();
    for slot in 1..=255 {
        for (ep, ix) in [(slot, 0), (0, slot)] {
            let mut s = rows(1);
            s[15][0] = 10;
            refs(&mut s, 0, ep, ix);
            let raw = stream(s);
            let out = fast_bcpack::decode_chunk(Mode::Bc6h, &raw, 1, &t).unwrap();
            assert_eq!(out.blocks.len(), 16);
            assert_eq!(out.unfitted_blocks, 0);
            assert_eq!(out.dictionary_refs, 1);
            assert_eq!(out.blocks, bc6h::decode(&raw, 16, &t.bc6h).unwrap().blocks);
        }
    }
}
