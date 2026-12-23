//! Per-opcode tally of the DXIL the translator emits (`LARP_OP_TALLY=1`).
//!
//! A fixed table of lock-free counters, one per DXIL opcode, with the first
//! name seen at each opcode kept beside it: the hot path is one atomic add and
//! never allocates. The table is dumped at process exit. The translator's
//! call sites are documented in `impl-op-tally.md` (this module owns no emit
//! file).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::*};

/// The switch: `LARP_OP_TALLY=1` (any value but `0`) turns the tally on.
pub const SWITCH: &str = "LARP_OP_TALLY";

/// Slots of the fixed table: DXIL opcodes are small (the translator's highest
/// is 221, `isHelperLane.i1`).
pub const SLOTS: usize = 512;

/// Bytes kept of an opcode's first name.
const NAME: usize = 48;

static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static NAME_BYTES: [[AtomicU8; NAME]; SLOTS] =
    [const { [const { AtomicU8::new(0) }; NAME] }; SLOTS];
static NAME_LEN: [AtomicU8; SLOTS] = [const { AtomicU8::new(0) }; SLOTS];
static NAMED: [AtomicBool; SLOTS] = [const { AtomicBool::new(false) }; SLOTS];
static OVERFLOW: AtomicU64 = AtomicU64::new(0);
static ENABLED: OnceLock<bool> = OnceLock::new();
#[cfg(test)]
static FORCED: AtomicBool = AtomicBool::new(false);

/// Whether the tally is on (the switch is read once).
pub fn enabled() -> bool {
    #[cfg(test)]
    if FORCED.load(Relaxed) {
        return true;
    }
    *ENABLED.get_or_init(|| std::env::var_os(SWITCH).is_some_and(|v| v != "0"))
}

/// Counts one emitted DXIL instruction of `opcode`, named `name`.
///
/// The hot path is a switch load and one relaxed add; the name of an opcode is
/// copied into its slot only by the first instruction of that opcode, and
/// nothing allocates.
#[inline]
pub fn count(opcode: u32, name: &str) {
    if !enabled() {
        return;
    }
    #[cfg(not(test))]
    {
        static HOOK: std::sync::Once = std::sync::Once::new();
        HOOK.call_once(register_dump);
    }
    let slot = opcode as usize;
    if slot < SLOTS {
        if COUNTS[slot].fetch_add(1, Relaxed) == 0 {
            name_slot(slot, name);
        }
    } else {
        OVERFLOW.fetch_add(1, Relaxed);
    }
}

/// Keeps `name` in `slot`, once: the first instruction of an opcode does it.
#[cold]
fn name_slot(slot: usize, name: &str) {
    if NAMED[slot].swap(true, AcqRel) {
        return;
    }
    let bytes = name.as_bytes();
    let len = bytes.len().min(NAME);
    for (at, &byte) in bytes[..len].iter().enumerate() {
        NAME_BYTES[slot][at].store(byte, Relaxed);
    }
    NAME_LEN[slot].store(len as u8, Release);
}

/// The name kept in `slot`, if one was.
fn name_of(slot: usize) -> Option<String> {
    let len = usize::from(NAME_LEN[slot].load(Acquire));
    if len == 0 {
        return None;
    }
    let mut name = String::with_capacity(len);
    for at in 0..len {
        name.push(char::from(NAME_BYTES[slot][at].load(Relaxed)));
    }
    Some(name)
}

/// The tally as a table, largest first (`None` with the switch off or nothing
/// counted): `opcode name instructions` per row.
pub fn summary() -> Option<String> {
    if !enabled() {
        return None;
    }
    let mut rows: Vec<(u32, String, u64)> = Vec::new();
    let mut total = 0u64;
    for slot in 0..SLOTS {
        let count = COUNTS[slot].load(Relaxed);
        if count == 0 {
            continue;
        }
        total += count;
        rows.push((slot as u32, name_of(slot).unwrap_or_else(|| "(unnamed)".to_owned()), count));
    }
    let overflow = OVERFLOW.load(Relaxed);
    if overflow != 0 {
        total += overflow;
        rows.push((u32::MAX, "(opcode beyond the table)".to_owned(), overflow));
    }
    if rows.is_empty() {
        return None;
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    let mut text = format!(
        "{SWITCH}: {total} DXIL instructions over {} opcodes\nopcode\tname\tinstructions\n",
        rows.len()
    );
    for (opcode, name, count) in rows {
        text += &format!("{opcode}\t{name}\t{count}\n");
    }
    Some(text)
}

/// Prints the tally to stderr (`summary`).
pub fn dump() {
    if let Some(text) = summary() {
        eprint!("{text}");
    }
}

/// The process exit hook: one dump, after every translation.
#[cfg(not(test))]
extern "C" fn dump_at_exit() {
    dump();
}

#[cfg(not(test))]
fn register_dump() {
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> i32;
    }
    // SAFETY: `dump_at_exit` has static storage, touches only this module's
    // statics and stderr, and the CRT runs it at exit while both are alive.
    unsafe {
        atexit(dump_at_exit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TEST: Mutex<()> = Mutex::new(());

    fn clear() {
        for slot in 0..SLOTS {
            COUNTS[slot].store(0, Relaxed);
            NAMED[slot].store(false, Relaxed);
            NAME_LEN[slot].store(0, Relaxed);
        }
        OVERFLOW.store(0, Relaxed);
    }

    #[test]
    fn counts_each_opcode_and_keeps_its_first_name() {
        let _g = TEST.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        FORCED.store(true, Relaxed);
        count(139, "rawBufferLoad.i32");
        count(139, "rawBufferLoad.f32");
        count(40, "binary.i32");
        let text = summary().unwrap();
        assert!(text.contains("139\trawBufferLoad.i32\t2"), "{text}");
        assert!(text.contains("40\tbinary.i32\t1"), "{text}");
        assert!(text.contains("3 DXIL instructions"), "{text}");
        assert!(text.find("139").unwrap() < text.find("40").unwrap(), "largest first: {text}");
        FORCED.store(false, Relaxed);
        clear();
    }

    #[test]
    fn opcodes_past_the_table_go_to_the_overflow_row() {
        let _g = TEST.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        FORCED.store(true, Relaxed);
        count(SLOTS as u32, "wide");
        let text = summary().unwrap();
        assert!(text.contains("(opcode beyond the table)\t1"), "{text}");
        FORCED.store(false, Relaxed);
        clear();
    }

    #[test]
    fn nothing_counted_is_no_table() {
        let _g = TEST.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        assert_eq!(summary(), None);
    }
}
