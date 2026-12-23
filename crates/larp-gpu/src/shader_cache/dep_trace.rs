//! A translation's dependency trace: the inputs a cached translation was made
//! from, as one `(id, hash)` unit each, so a cache hit can prove that none of
//! them changed since it was written.
//!
//! A unit's identity is a hash of its domain and name, so it is stable across
//! builds: a changed value keeps the id and changes the digest, while a unit
//! added or removed is an id the other trace does not have. The trace is
//! therefore compared as a whole: an entry is served only when its units are
//! exactly the current ones, which is the safe reading without knowing which
//! units a translation actually read (PengVIn's build-time instrumentation,
//! `crates/pengvin-shader/build/trace.rs`, is what lets them accept a subset).

use std::collections::BTreeMap;

/// The trace format's version. Bump it when the encoding changes: an entry of
/// another version decodes to `None` and is translated again.
const FORMAT: u8 = 1;

/// A unit on disk: a 16-byte identity and a 32-byte digest.
const UNIT: usize = 16 + 32;
const HEADER: usize = 1 + 4;

/// One dependency's identity, stable across builds for the same domain/name.
type UnitId = [u8; 16];

/// The dependencies one translation read, and what each was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    units: BTreeMap<UnitId, [u8; 32]>,
}

impl Trace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a dependency of `domain` named `name` with `value`'s digest.
    pub fn add(&mut self, domain: &str, name: &str, value: &[u8]) {
        let mut hash = blake3::Hasher::new();
        hash.update(b"dep-value\0");
        hash.update(domain.as_bytes());
        hash.update(b"\0");
        hash.update(name.as_bytes());
        hash.update(b"\0");
        hash.update(value);
        self.add_hashed(domain, name, *hash.finalize().as_bytes());
    }

    /// Records one whose digest is already known.
    pub fn add_hashed(&mut self, domain: &str, name: &str, value: [u8; 32]) {
        self.units.insert(unit_id(domain, name), value);
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Whether both traces record the same units with the same values. A
    /// dependency added since is a difference too: a translation that did not
    /// see it may not be the one this build makes.
    pub fn matches(&self, other: &Trace) -> bool {
        self.units == other.units
    }

    /// The units that differ, for the log.
    pub fn differences(&self, other: &Trace) -> Vec<UnitId> {
        let mut out = Vec::new();
        for (id, hash) in &self.units {
            if other.units.get(id) != Some(hash) {
                out.push(*id);
            }
        }
        for id in other.units.keys() {
            if !self.units.contains_key(id) {
                out.push(*id);
            }
        }
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + self.units.len() * UNIT);
        out.push(FORMAT);
        out.extend((self.units.len() as u32).to_le_bytes());
        for (id, hash) in &self.units {
            out.extend(id);
            out.extend(hash);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Trace> {
        let (&format, rest) = bytes.split_first()?;
        if format != FORMAT {
            return None;
        }
        let (count, rest) = rest.split_first_chunk::<4>()?;
        let count = u32::from_le_bytes(*count) as usize;
        if rest.len() != count.checked_mul(UNIT)? {
            return None;
        }
        let mut units = BTreeMap::new();
        for record in rest.as_chunks::<UNIT>().0 {
            let (id, hash) = record.split_at(16);
            let id: UnitId = id.try_into().ok()?;
            let hash: [u8; 32] = hash.try_into().ok()?;
            if units.insert(id, hash).is_some() {
                return None;
            }
        }
        Some(Trace { units })
    }
}

fn unit_id(domain: &str, name: &str) -> UnitId {
    let mut hash = blake3::Hasher::new();
    hash.update(b"dep-id\0");
    hash.update(domain.as_bytes());
    hash.update(b"\0");
    hash.update(name.as_bytes());
    hash.finalize().as_bytes()[..16]
        .try_into()
        .expect("16 bytes")
}
