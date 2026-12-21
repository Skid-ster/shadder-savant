// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
use fast_bcpack::{decode, encode, format::Mode, Tables, TABLES_SIZE};

const RANKS: usize = 128 * 9 * 2;
const CONTROLS: usize = RANKS + 256 + 64 + 256 + 64 + 64;
const BC1: usize = CONTROLS + 512 * 2;
const BC3: usize = BC1 + 255 * 22;
const BC6H: usize = BC3 + 255 * (40 + 18 + 36);
const BC7: usize = BC6H + 255 * 58;

fn refused(bytes: &[u8]) -> String {
    Tables::parse(bytes).err().expect("refused").to_string()
}

#[test]
fn synthetic_file_parses() {
    let file = encode::synthetic_tables(1);
    assert_eq!((file.len(), TABLES_SIZE), (77_982, 77_982));
    assert_eq!(BC7 + 255 * 116, TABLES_SIZE);
    Tables::parse(&file).unwrap();
}

#[test]
fn malformed_files_are_refused() {
    let file = encode::synthetic_tables(2);
    assert!(refused(&file[1..]).contains("wrong size"));
    let mut wrong = file.clone();
    wrong[2] ^= 1;
    assert!(refused(&wrong).contains("rANS models"));
    let mut wrong = file.clone();
    let code = (0..512)
        .find(|c| file[CONTROLS + 2 * c..][..2] == [0, 0])
        .unwrap();
    wrong[CONTROLS + 2 * code] = 0xc8;
    assert!(refused(&wrong).contains("BC7 control"));
    let mut wrong = file.clone();
    wrong[BC1] = 32;
    assert!(refused(&wrong).contains("BC1 dictionary"));
    let mut wrong = file.clone();
    wrong[BC3 + 1] = 64;
    assert!(refused(&wrong).contains("BC3 dictionary"));
    let mut wrong = file.clone();
    wrong[BC6H + 25] = 0;
    assert!(refused(&wrong).contains("BC6H dictionary entry has no mode"));
    let mut wrong = file.clone();
    wrong[BC7 + 50] = 5;
    assert!(refused(&wrong).contains("BC7 dictionary"));
}

#[test]
fn decode_checks_its_arguments() {
    let tables = Tables::parse(&encode::synthetic_tables(3)).unwrap();
    let (stream, _) = encode::synthetic_bc1(3, 4, 16);
    for (bc, len) in [(0, 32), (2, 64), (8, 64), (1, 0), (1, 12), (3, 40)] {
        let err = decode(bc, &stream, &mut vec![0; len], &tables).unwrap_err();
        assert!(err.to_string().starts_with("BCPack: "), "{err}");
    }
}

#[test]
fn decode_ignores_bytes_after_the_stream() {
    let tables = encode::tables(4);
    let mut rng = encode::Rng(0x7a11);
    for mode in Mode::ALL {
        let bc = mode.name()[2..3].parse().unwrap();
        for blocks in [255, 256, 257] {
            let (stream, _) = encode::synthetic(mode, blocks as u64, blocks, 64, &tables);
            let mut out = vec![0; blocks * mode.block_bytes()];
            decode(bc, &stream, &mut out, &tables).unwrap();
            for len in [1, 31, 257] {
                let random = (0..len).map(|_| rng.below(255) as u8 + 1).collect();
                for tail in [vec![0; len], vec![0xff; len], random] {
                    let mut padded = [&stream[..], &tail].concat();
                    let mut again = vec![0x5a; out.len()];
                    decode(bc, &padded, &mut again, &tables).unwrap();
                    assert_eq!(again, out, "{mode:?}, {blocks} blocks, {len} bytes after");
                    padded.truncate(stream.len() - 1);
                    let mut kept = vec![0x5a; out.len()];
                    assert!(decode(bc, &padded, &mut kept, &tables).is_err());
                    assert!(kept.iter().all(|&b| b == 0x5a), "{mode:?}: a refusal wrote");
                }
            }
        }
    }
}

#[test]
fn tables_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Tables>();
}
