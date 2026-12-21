// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Heap allocations of `decode`, counted per thread: synthetic streams only.

use fast_bcpack::encode;
use fast_bcpack::format::Mode;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn a_warm_thread_decodes_without_allocating() {
    let t = encode::tables(1);
    let largest_kept = (Mode::Bc7, 262_144);
    for (mode, blocks) in Mode::ALL
        .map(|m| (m, 4096))
        .into_iter()
        .chain([largest_kept])
    {
        let (stream, _) = encode::synthetic(mode, 9, blocks, 300, &t);
        let mut dst = vec![0; blocks * mode.block_bytes()];
        let bc = mode.codec() / 4;
        fast_bcpack::decode(bc, &stream, &mut dst, &t).unwrap();
        let before = ALLOCATIONS.with(Cell::get);
        fast_bcpack::decode(bc, &stream, &mut dst, &t).unwrap();
        assert_eq!(
            ALLOCATIONS.with(Cell::get) - before,
            0,
            "{mode:?}, {blocks} blocks"
        );
    }
}
