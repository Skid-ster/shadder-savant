// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Fast decoder for Xbox Series BCPack texture streams (BC1-BC5, BC6H and BC7), a fork of bcpack-rs.
//!
//! BCPack is the rANS entropy layer the Xbox Series MDU puts over BCn blocks.
//! This crate decodes BC1 (`0x04`), BC2 (`0x08`), BC3 (`0x0C`), BC4 (`0x10`),
//! BC5 (`0x14`), BC6H (`0x18`) and BC7 (`0x1C`) chunks to plain BCn blocks,
//! with the format's constant tables from the file ports already ship
//! (`bcpack-tables.bin`, [`TABLES_SIZE`] bytes) and, for BC2, from
//! [`Tables::with_bc2`]:
//!
//! ```no_run
//! let tables = fast_bcpack::Tables::parse(&std::fs::read("bcpack-tables.bin")?)?;
//! let chunk = std::fs::read("chunk.bin")?;
//! let mut blocks = vec![0; 4096 * 8];
//! fast_bcpack::decode(1, &chunk, &mut blocks, &tables)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Modules:
//! * [`rans`]: the cycle-level MDU rANS decoder (entropy layer, 12, 15 or 16 lanes);
//! * [`bc1`]: lane symbols -> BC1 endpoints and index words;
//! * [`format`](mod@format): mode metadata, lane widths, back-references and dictionary addressing;
//! * [`bc2`]: lane symbols -> BC2 blocks;
//! * [`bcn`]: lane symbols -> BC3, BC4 and BC5 blocks;
//! * [`bc6h`]: native BC6H reconstruction with caller-supplied preset histories;
//! * [`bc7`]: lane symbols -> BC7 blocks (plus block pack/unpack);
//! * [`encode`]: a synthetic encoder used by the tests;
//! * [`tables`]: the exact model tables, generated from Microsoft's
//!   MIT-licensed `silicon-rans` Verilog.
//!
//! See bcpack-rs' [spec](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/BCPACK_SPEC.md) and
//! [findings](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/findings/bc345-bc7.md) for the format and the evidence
//! behind it.

pub mod bc1;
pub mod bc2;
pub mod bc6h;
mod bc6h_layout;
pub mod bc7;
pub mod bcn;
pub mod encode;
pub mod format;
pub mod rans;
mod table_file;
pub mod tables;

pub use table_file::{Tables, TABLES_SIZE};

use std::cell::RefCell;
use std::fmt;

/// The crate's version. Decoded blocks depend on it and on the tables alone,
/// so the two can key a cache of them.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Why a stream or a table file was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Error {
        Error(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BCPack: {}", self.0)
    }
}

impl std::error::Error for Error {}

impl From<rans::DecodeError> for Error {
    fn from(e: rans::DecodeError) -> Error {
        Error(e.to_string())
    }
}

/// Unpacks `src`, a stream of BC format `bc` (1-7, 6 for BC6H), into `dst`,
/// whose length gives the block count. BC2 needs [`Tables::with_bc2`]. Bytes
/// after the end of the stream are ignored; a stream that runs out is an
/// error. `dst` is left untouched on an error.
///
/// Each thread keeps its working buffer between calls (up to 8 MiB), so a
/// thread decodes a chunk no larger than one it decoded before without
/// allocating.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    use format::Mode;
    let mode = match bc {
        1 => Mode::Bc1,
        2 => Mode::Bc2,
        3 => Mode::Bc3,
        4 => Mode::Bc4,
        5 => Mode::Bc5,
        6 => Mode::Bc6h,
        7 => Mode::Bc7,
        _ => return Err(Error::new("unsupported BC format")),
    };
    let size = mode.block_bytes();
    if dst.is_empty() || !dst.len().is_multiple_of(size) {
        return Err(Error::new(
            "the destination is not a whole number of blocks",
        ));
    }
    needs_bc2(mode, tables)?;
    let done = RECORDS.with_borrow_mut(|records| {
        let done = decode_records(mode, src, dst, tables, records).is_some();
        if records.capacity() > RETAINED_RECORDS {
            *records = Vec::new();
        }
        done
    });
    if !done {
        dst.copy_from_slice(&decode_chunk_lanes(mode, src, dst.len() / size, tables)?.blocks);
    }
    Ok(())
}

/// The most of its working buffer a thread keeps between [`decode`] calls:
/// records for 262,144 BC6H or BC7 blocks (4 MiB of output).
const RETAINED_RECORDS: usize = (8 << 20) + rans::RECORD_SLACK;

thread_local! {
    static RECORDS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// A decoded chunk in stored block order, including entropy and rebuild diagnostics.
pub struct DecodedChunk {
    pub blocks: Vec<u8>,
    pub dictionary_refs: usize,
    pub unfitted_blocks: usize,
    pub consumed: usize,
    pub cycles: u64,
}

/// Where BC3, BC4 and BC5 keep their tables in [`Tables`].
fn bcn_slot(mode: format::Mode) -> usize {
    match mode {
        format::Mode::Bc3 => 0,
        format::Mode::Bc4 => 1,
        _ => 2,
    }
}

/// [`decode`] with the diagnostics it drops.
pub fn decode_chunk(
    mode: format::Mode,
    chunk: &[u8],
    blocks: usize,
    tables: &Tables,
) -> Result<DecodedChunk, rans::DecodeError> {
    needs_bc2(mode, tables)?;
    if let Some(mut out) = zeroed(blocks.checked_mul(mode.block_bytes())) {
        if let Some((dictionary_refs, consumed, cycles)) =
            decode_records(mode, chunk, &mut out, tables, &mut Vec::new())
        {
            return Ok(DecodedChunk {
                blocks: out,
                dictionary_refs,
                unfitted_blocks: 0,
                consumed,
                cycles,
            });
        }
    }
    decode_chunk_lanes(mode, chunk, blocks, tables)
}

fn needs_bc2(mode: format::Mode, tables: &Tables) -> Result<(), rans::DecodeError> {
    if mode == format::Mode::Bc2 && tables.bc2.is_none() {
        return Err(rans::DecodeError::Invalid(
            "BC2 needs its tables (Tables::with_bc2)".into(),
        ));
    }
    Ok(())
}

/// `len` zero bytes, if they can be had.
fn zeroed(len: Option<usize>) -> Option<Vec<u8>> {
    let len = len?;
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, 0);
    Some(v)
}

fn decode_chunk_lanes(
    mode: format::Mode,
    chunk: &[u8],
    blocks: usize,
    t: &Tables,
) -> Result<DecodedChunk, rans::DecodeError> {
    use format::Mode;
    let lanes = mode.decode_symbols(chunk, blocks)?;
    let (blocks, dictionary_refs, unfitted_blocks) = match mode {
        Mode::Bc6h => {
            let r = bc6h::assemble(&lanes, &t.bc6h)?;
            (r.blocks, r.dictionary_refs, 0)
        }
        Mode::Bc1 => {
            let r = bc1::assemble(&lanes, &t.window, &t.quads, &t.history);
            (r.blocks, r.prestart_refs, r.unfitted_blocks)
        }
        Mode::Bc2 => {
            let r = bc2::assemble(&lanes, t.bc2.as_ref().expect("checked by decode_chunk"));
            (r.blocks, r.dictionary_refs, r.unfitted_blocks)
        }
        Mode::Bc7 => {
            let r = bc7::assemble(&lanes, &t.bc7);
            if r.unknown_controls != 0 {
                return Err(rans::DecodeError::Invalid(format!(
                    "{} unknown BC7 controls",
                    r.unknown_controls
                )));
            }
            (r.blocks, r.dictionary_refs, r.unfitted_blocks)
        }
        mode => {
            let r = bcn::assemble(&lanes, &t.bcn[bcn_slot(mode)]);
            (r.blocks, r.dictionary_refs, r.unfitted_blocks)
        }
    };
    if unfitted_blocks != 0 {
        return Err(rans::DecodeError::Invalid(format!(
            "{unfitted_blocks} blocks depend on unknown table entries"
        )));
    }
    Ok(DecodedChunk {
        blocks,
        dictionary_refs,
        unfitted_blocks,
        consumed: lanes.consumed,
        cycles: lanes.cycles,
    })
}

/// [`decode_chunk`] through one record per block, where the lane decoder can
/// give them, into `out` (whole blocks): the dictionary references, the
/// bytes consumed and the clocks. `None`, with `out` untouched, sends the
/// chunk down the general path, which also reports every error.
fn decode_records(
    mode: format::Mode,
    chunk: &[u8],
    out: &mut [u8],
    t: &Tables,
    records: &mut Vec<u8>,
) -> Option<(usize, usize, u64)> {
    use format::Mode;
    let (consumed, cycles) = rans::decode_records(
        chunk,
        mode.alphabet_bits(),
        out.len() / mode.block_bytes(),
        mode.symbols_per_block(),
        records,
    )?;
    let records = records.as_slice();
    let dictionary_refs = match mode {
        Mode::Bc1 => bc1::assemble_records(records, out, &t.window, &t.quads, &t.history)?,
        Mode::Bc2 => bc2::assemble_records(records, out, t.bc2.as_ref()?),
        Mode::Bc7 => bc7::assemble_records(records, out, &t.bc7)?,
        Mode::Bc6h => bc6h::assemble_records(records, out, &t.bc6h)?,
        mode => {
            let k = bcn_slot(mode);
            bcn::assemble_records(records, out, &t.bcn[k], t.packed[k].as_ref()?)
        }
    };
    Some((dictionary_refs, consumed, cycles))
}

#[cfg(test)]
mod tests {
    use super::*;
    use format::Mode;

    #[test]
    fn record_path_matches_the_lane_path() {
        let tables = [1, 2].map(encode::tables);
        let mut rng = encode::Rng(0x2ec0);
        for (t, mode) in tables.iter().flat_map(|t| Mode::ALL.map(|mode| (t, mode))) {
            let mut taken = 0;
            for (seed, blocks) in [(1, 1), (2, 17), (3, 256), (4, 1000), (5, 4096)] {
                let (stream, _) = encode::synthetic(mode, seed, blocks, 300, t);
                let mut inputs = vec![stream.clone(), stream[..stream.len() - 1].to_vec()];
                for _ in 0..16 {
                    let mut damaged = stream.clone();
                    let at = rng.below(stream.len() as u64) as usize;
                    damaged[at] ^= 1 << rng.below(8);
                    inputs.push(damaged);
                }
                let mut padded = stream.clone();
                padded.extend([0, 0, 0, 7]);
                inputs.push(padded);
                for input in &inputs {
                    let lanes = decode_chunk_lanes(mode, input, blocks, t);
                    let mut out = vec![0; blocks * mode.block_bytes()];
                    let Some((dictionary_refs, consumed, cycles)) =
                        decode_records(mode, input, &mut out, t, &mut Vec::new())
                    else {
                        assert!(out.iter().all(|&b| b == 0), "{mode:?}: a refusal wrote");
                        continue;
                    };
                    taken += 1;
                    let lanes = lanes.expect("the record path takes only chunks that decode");
                    assert_eq!(
                        (out, dictionary_refs, 0, consumed, cycles),
                        (
                            lanes.blocks,
                            lanes.dictionary_refs,
                            lanes.unfitted_blocks,
                            lanes.consumed,
                            lanes.cycles
                        ),
                        "{mode:?}, {blocks} blocks"
                    );
                }
            }
            assert!(
                taken >= 5,
                "{mode:?}: the record path decoded only {taken} chunks"
            );
        }
    }
}
