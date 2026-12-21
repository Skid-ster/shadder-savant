# Replacing a port's BCPack decoder with fast-bcpack

For authors of Xbox-to-Windows ports that carry their own BCPack decoder: a module with `Tables::builtin()`,
`decode(bc, src, dst, &tables)` and an `IDENTITY` cache key, which reads the format's tables from
`bcpack-tables.bin`. This guide swaps the module's insides for fast-bcpack and leaves its callers as they are.
fast-bcpack decodes the same streams to the same bytes, four to five times as fast on one core (see the
[README](../README.md#speed)).

## Before you start

- Check that your table file is 77,982 bytes. The one ports share has SHA-256
  `1f1d4760419202bb5672f0c428ce51e456b5d08fbaec8f371d043fd94e01c36b`.
- List what your callers use from the module. Usually that is `Tables::builtin()`, `decode` and `IDENTITY`,
  sometimes `TABLES_SIZE`.

## 1. Add the dependency

In the crate that holds the module:

```toml
[dependencies]
fast-bcpack = "0.2"
```

## 2. Replace the module

Keep `bcpack-tables.bin` beside the module, and replace the module's code with:

```rust
//! BCPack decoding, by fast-bcpack.

pub use fast_bcpack::{Error, TABLES_SIZE};

const TABLE_FILE: &[u8] = include_bytes!("bcpack-tables.bin");

/// What fixes a decode's bytes: key a cache of decoded results with it.
pub const IDENTITY: [&[u8]; 2] = [fast_bcpack::VERSION.as_bytes(), TABLE_FILE];

pub struct Tables(fast_bcpack::Tables);

impl Tables {
    /// The tables this port ships with.
    pub fn builtin() -> Result<Tables, Error> {
        Tables::parse(TABLE_FILE)
    }

    pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
        fast_bcpack::Tables::parse(bytes).map(Tables)
    }
}

/// Unpacks `src`, a stream of BC format `bc`, into `dst`, whose length gives the block count.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    fast_bcpack::decode(bc, src, dst, &tables.0)
}
```

## 3. Keep BC2, if you decode it

The table file has no BC2 tables. If your port keeps BC2's rank table and dictionary in a file of their own,
as `RANK: [[u8; 4]; 256]` and `DICTIONARY: [([u8; 16], [u8; 6], [u8; 16]); 255]`, keep that file, hand the two
over in `parse`, and add the file to `IDENTITY`:

```rust
#[path = "bcpack_bc2_tables.rs"]
mod bc2_tables;

pub const IDENTITY: [&[u8]; 3] = [
    fast_bcpack::VERSION.as_bytes(),
    TABLE_FILE,
    include_bytes!("bcpack_bc2_tables.rs"),
];

impl Tables {
    pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
        fast_bcpack::Tables::parse(bytes)?
            .with_bc2(&bc2_tables::RANK, &bc2_tables::DICTIONARY)
            .map(Tables)
    }
}
```

Without them, `decode(2, ...)` returns an error.

## 4. Remove what the old decoder needed

- Its internals, and the tests that reach into them: lane engines, reference oracles, strip sizes. Keep the
  tests that decode through `decode`.
- A switch back to the old reading of the BC7 dictionary, and its part of your cache key. fast-bcpack reads
  the dictionary one way only, the way the SDK's decoder does.

## 5. Check the result

1. Build, and run the tests that decode through the module. Streams with expected output from the SDK
   decode to that output.
2. If you keep a store of decoded results, decode a sample of its entries again and compare them before the
   store is rebuilt: its key changes with `IDENTITY`. On 475 requests from a retail title none differed.

## What behaves differently

- **Models.** `Tables::parse` refuses a table file whose rANS models are not the MDU's, since fast-bcpack
  decodes with the hardware's fixed models. A test that writes its own table file must keep them;
  `fast_bcpack::encode::synthetic_tables` writes such a file.
- **`dst` on error.** It is left untouched; it never holds part of the output.
- **Errors.** The text differs, still prefixed `BCPack: `, and `Error` is not `Copy`.
- **CPU.** The AVX2 decoder runs when the CPU has AVX2, BMI1, POPCNT and LZCNT, detected at run time. Older
  CPUs get the same output from the scalar decoder. BC7 blocks are packed with BMI2 `pext` and `pdep` where the
  CPU has BMI2 and runs them in hardware, which AMD and Hygon CPUs before family 19h (Zen 3) do not; the output
  is the same either way.
- **Threads.** `Tables` is `Send + Sync`: build it once and share it, as before.

## Credit

fast-bcpack is licensed MIT OR Apache-2.0, which GPL projects can use. Credit it in your README or credits
section: `fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)`.
