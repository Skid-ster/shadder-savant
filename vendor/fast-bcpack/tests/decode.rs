// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! `decode` into the caller's buffer: synthetic streams only (no game bytes).

use fast_bcpack::encode::{self, Rng};
use fast_bcpack::format::Mode;

const BLOCKS: usize = 256;

fn bc(mode: Mode) -> u8 {
    mode.codec() / 4
}

#[test]
fn a_refused_stream_leaves_dst_untouched() {
    let t = encode::tables(1);
    let mut rng = Rng(0xd57);
    for mode in Mode::ALL {
        let (stream, _) = encode::synthetic(mode, 9, BLOCKS, 300, &t);
        let mut refused = 0;
        for _ in 0..64 {
            let mut damaged = stream.clone();
            let at = rng.below(stream.len() as u64) as usize;
            damaged[at] ^= 1 << rng.below(8);
            let mut dst = vec![7; BLOCKS * mode.block_bytes()];
            if fast_bcpack::decode(bc(mode), &damaged, &mut dst, &t).is_err() {
                refused += 1;
                assert!(dst.iter().all(|&b| b == 7), "{mode:?}");
            }
        }
        assert!(refused > 0, "{mode:?}: every damaged stream decoded");
    }
}

#[test]
fn unknown_bc7_controls_leave_dst_untouched() {
    let (ours, theirs) = (encode::tables(1), encode::tables(2));
    let (stream, _) = encode::synthetic(Mode::Bc7, 5, BLOCKS, 300, &theirs);
    let mut dst = vec![7; BLOCKS * 16];
    assert!(fast_bcpack::decode(7, &stream, &mut dst, &ours).is_err());
    assert!(dst.iter().all(|&b| b == 7));
}

#[test]
fn unavailable_bc6h_presets_leave_dst_untouched() {
    let (stream, _) = encode::synthetic(Mode::Bc6h, 3, BLOCKS, 300, &encode::tables(1));
    let mut refused = 0;
    for preset in 1..256 {
        let mut t = encode::tables(1);
        t.bc6h.endpoints[preset] = None;
        let mut dst = vec![7; BLOCKS * 16];
        if fast_bcpack::decode(6, &stream, &mut dst, &t).is_err() {
            refused += 1;
            assert!(dst.iter().all(|&b| b == 7), "preset {preset}");
        }
    }
    assert!(refused > 0);
}

#[test]
fn an_undefined_bc6h_control_leaves_dst_untouched() {
    let t = encode::tables(1);
    let (_, mut lanes) = encode::synthetic(Mode::Bc6h, 4, BLOCKS * 2, 300, &t);
    let late = BLOCKS + 44;
    lanes[15][2 * late..2 * late + 2].copy_from_slice(&[14, 0]);
    let fragments: Vec<Vec<encode::Fragment>> = lanes
        .iter()
        .map(|lane| {
            lane.chunks(300)
                .map(|s| encode::Fragment {
                    symbols: s.to_vec(),
                    q: 7,
                    z: 0,
                })
                .collect()
        })
        .collect();
    let stream = encode::encode_lanes(Mode::Bc6h.alphabet_bits(), &fragments).unwrap();
    let mut dst = vec![7; BLOCKS * 2 * 16];
    let refused = fast_bcpack::decode(6, &stream, &mut dst, &t).unwrap_err();
    assert!(
        refused.to_string().contains(&format!("at block {late}")),
        "{refused}"
    );
    assert!(dst.iter().all(|&b| b == 7));
}
