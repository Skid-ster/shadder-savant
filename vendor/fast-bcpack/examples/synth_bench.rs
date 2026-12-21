// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Decode speed on synthetic chunks (no game data): `cargo run --release --example synth_bench`.
//! Prints, per format and chunk size, the lanes alone and the whole chunk decode, best of several.
use fast_bcpack::format::Mode;
use fast_bcpack::{decode_chunk, encode};
use std::time::Instant;

fn best(mut f: impl FnMut(), secs: f64) -> f64 {
    let (start, mut best) = (Instant::now(), f64::MAX);
    while start.elapsed().as_secs_f64() < secs {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64());
    }
    best
}

fn main() {
    let tables = encode::tables(1);
    for mode in Mode::ALL {
        for blocks in [4_096usize, 16_384, 65_536, 524_288] {
            let stream = encode::synthetic(mode, 7, blocks, 4096, &tables).0;
            let out = (blocks * mode.block_bytes()) as f64 / 1e6;
            let lanes = best(
                || {
                    drop(std::hint::black_box(
                        mode.decode_symbols(&stream, blocks).unwrap(),
                    ))
                },
                1.5,
            );
            let whole = best(
                || {
                    drop(std::hint::black_box(
                        decode_chunk(mode, &stream, blocks, &tables).unwrap(),
                    ))
                },
                1.5,
            );
            println!(
                "{:>4} {:>7} blocks ({:5.1} MB out, {:5.1} MB in): lanes {:6.1} MB/s, whole {:6.1} MB/s of output",
                mode.name(),
                blocks,
                out,
                stream.len() as f64 / 1e6,
                out / lanes,
                out / whole
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_inputs_satisfy_strict_decoding() {
        let tables = encode::tables(1);
        for mode in Mode::ALL {
            for blocks in [1, 512, 4096] {
                let stream = encode::synthetic(mode, 7, blocks, 4096, &tables).0;
                let out = decode_chunk(mode, &stream, blocks, &tables).unwrap();
                assert_eq!(out.unfitted_blocks, 0);
                assert_eq!(out.consumed, stream.len());
                assert_eq!(out.blocks.len(), blocks * mode.block_bytes());
            }
        }
    }
}
