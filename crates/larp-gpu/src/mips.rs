//! Streamed mip levels held on the card only, under handles.
//!
//! The title's mip streaming kept the address of a range of its memory in a
//! texture's memory field (+0x18) and in a job entry, read the levels' bytes
//! into that range and made its views at the address. Its functions that did
//! so are replaced whole (`apps/larp` `mips.rs`) and ask this module for a
//! handle where they asked the pager for a range: the levels' bytes pass
//! through a buffer of this module's for the time of their read, are detiled
//! into upload memory and copied into a host texture, and the title's views
//! of the texture are host views of the handle's texture.
//!
//! A mip handle is one range of the title's: a level set the title loads whole
//! into a range of its own ([`Kind::Whole`]: one handle per load), or a
//! texture's in-place memory from its first in-place residency to its
//! release ([`Kind::InPlace`]: the handle stays while the level set changes
//! under it, [`set_levels`]). A piece of a range is named by its offset from
//! the value the title's memory field held for the range; nothing is added
//! to a handle.
//!
//! Every function here may be called on any thread and takes no lock of the
//! title's; none calls into the title. The title's mip functions call them
//! on the stream tick's thread under `g_tex_mip_lock`, the view writers on
//! whatever thread makes or views a texture.
//!
//! **Handles.** Bit 62 ([`HANDLE`]), a generation of 16 bits and an index of
//! 24 bits (bits 24-39 and 0-23); the bits between are 0, as a view's
//! record carries the 40 below them where a placed view has its address
//! (`crate::descriptor` `MIP`). An index goes back to the end of a queue at
//! its handle's release and its generation moves on (never to 0), so a
//! handle used after its release names no record (counted), and generation
//! 0 names none ever: a value of another shape is recorded so.
//!
//! **Changes.** A handle's level set changes only through a change: the
//! hand-out's (the levels from `first`), or one [`set_levels`] opens. Each
//! has a host texture of its own (`crate::texevents::Hosted`, made by the
//! first that needs it) of the levels from its first on, and the new levels
//! (those the handle did not hold before it: all of a hand-out's). A read
//! of the change ([`read_into`]) gets a buffer of the read's size; when all
//! its bytes have landed, the levels of the change whose bytes lie whole in
//! it (by the class layout's offsets, slice after slice) are detiled into
//! upload memory and their uploads into the change's texture queued, on the
//! thread that landed the last bytes. A change is complete when it was
//! [`issued`] and all its buffers are detiled, and the changes of a handle
//! complete in the order they were opened (the first waits for none; a
//! later one for the one before): at completion the levels it keeps are
//! copied on the card from the texture the handle shows (the one before
//! it), its texture becomes the handle's (the registry's entry at the
//! handle, `crate::texevents::handle_shows`), and the slots showing the
//! handle are made again at the next drain, after its copies.
//!
//! A texture per change, where the console mapped pages into one range: a
//! host texture whose levels come and go in place would be a reserved
//! (tiled) one, which Direct3D 12 guarantees at this layer's floor only for
//! a single 2D texture (an array or cube with a full chain needs tier 4, a
//! volume tier 3; vkd3d-proton refuses the same). One path serves every
//! kind. The bytes are detiled on the CPU: detiling on the card would save
//! the CPU's second pass over them, not the buffer.
//!
//! **Completion.** A buffer's bytes land in pieces (a read is cut into
//! requests that finish on several workers in any order): each request
//! that names memory in a buffer says so when it ends ([`landed`], with the
//! bytes of its destination), and the buffer is complete when every byte of
//! it has landed. A byte two requests bring (requests that overlap, or one
//! said twice) counts once, and is said: the sizes said adding up to the
//! buffer's is no completion, as bytes no request has written yet would be
//! detiled. The storage queue writes a request's status entry after that
//! call, so a change is complete, and its copies queued, before the title's
//! poll can see its reads done.
//!
//! **Order.** The uploads, card copies and exchanges are one list in the
//! order they were queued (`Host::texture_send`, ahead of the submission's
//! lists): a change's uploads come before its completion, which comes after
//! the completion of the change before it, so a card copy follows its
//! source's uploads. Until the drain that sends a new texture's copies, a
//! making of a slot showing the handle finds the texture before it
//! (`crate::texevents::handle_shows`), whose copies are ahead of every list
//! sent since; a slot made again is held on its old texture until the
//! new one's copies run before every list that can read it
//! (`crate::texevents::hold`).
//!
//! **Locks.** One lock over the handles and their buffers, taken before the
//! registry's and the upload queue's, never under either. The detiling runs
//! with no lock; what it made is queued under the handles' lock, with the
//! completion that may follow.
//!
//! **Release.** The record goes, and the entry with it
//! (`crate::texevents::handle_released`): the slots showing its texture keep
//! it until their lists have finished (`crate::texevents::linger`), and the
//! texture is retired when no list, slot or queued copy holds it
//! (`crate::host::retire`). Buffers of a released handle are kept until
//! their bytes have landed, and dropped then.
//!
//! A buffer's memory is not dropped with the buffer: what holds it is the
//! buffer (until every byte has landed) and each storage request that names
//! memory in it, from the request's enqueue, where its destination is asked
//! ([`destination`], a [`Hold`]), to its end ([`landed`], or the request
//! dropped unrun). It is freed with the last of them, so a request still to
//! start or still writing never writes memory that is gone, whatever the
//! bytes said landed; and while a request holds it no other buffer is made
//! at its address, so a request's end names its own buffer.
//!
//! **Kept textures.** A mip handle's texture is named by its content
//! ([`Name`]): the hash of its mip file's path (the file record's +36), the
//! texinfo's index in that file, and the first title level it holds; what
//! names the bytes of a level set for the whole run.
//! Not the file's index or the texinfo's address (reused
//! after an unregister), not the texture's key alone (two files may hold
//! it). The name has no kind: a level's texels on the card are the same
//! whichever read brought them, whole or in place, shifted or not (the
//! host texture of a description and first level is one shape,
//! `crate::texevents::handle_shape`; the kind and `shifted` change only
//! where the read's bytes lie, which the detiling undoes). That is a
//! premise, checked by `LARP_KEPT_CHECK` ([`kept_check`]).
//!
//! The store ([`Store`], under the handles' lock) indexes every complete
//! such texture on the card by its name, with its users: the handles that
//! show it and the open changes that took it. A texture enters it when a
//! change that made it completes with every piece of its levels in it (its
//! own reads and the card copies of the levels it keeps, from a texture
//! that was whole too); one of a name whose texture a handle shows already
//! is shown, not indexed, and retired as before. A texture whose users are
//! gone is kept (the kept side): where it was retired before, at its
//! handle's release and when a completed change puts another texture in
//! its place. One the host never made is not kept; one the title's CPU
//! reads (`cpu_read`) is never named. Loaded handles have no name.
//!
//! Where a change is opened ([`hand_out`], [`set_levels`]) the store is
//! asked for the name at the change's first level. Found (shown, or kept:
//! the kept one goes back to the shown side), the change takes that
//! texture as a user: no buffer, no read, no detiling, no upload, no card
//! copy, and it is complete when it is [`issued`] (in its turn among the
//! handle's changes, as a drop in place is). The front end asks
//! ([`wants_reads`]) and makes no storage read for such a change; the
//! job's stamp, lists and the pool's count stay the title's. Not found, the
//! change is as before.
//!
//! The order that makes a found texture safe to show: a texture is in the
//! store only once the change that made it completed, and that change
//! queued every op that writes the texture (its uploads, the card copies
//! into it) before its own exchange, under the queue's lock; nothing writes
//! a texture after that. The found change's exchange is queued after them,
//! so the drain sends the texture's copies (if they are still queued: a
//! texture shown, or kept, before its first drain) ahead of the exchange
//! and of the slots it makes again; the texture's `sent` is its first
//! drain's, kept (`crate::texevents::Hosted::set_sent`), so a slot made
//! to show a texture drained long ago is not held, and one drained in the
//! same submission is held until that submission's lists are behind it, as
//! any new texture. A texture shown by two handles is two registry entries
//! of one `Hosted` (`crate::texevents::handle_shows`): the `Arc` is the
//! card resource and its drain state, shared; what is per entry (its
//! slots, their holds and lingers) is the registry's, by handle.
//!
//! **The limit.** The kept textures are a cache of the card's budget
//! (`crate::cardmem`): they may hold what the target leaves. While the
//! card's use is far under the target nothing is dropped, and the host
//! textures' heaps grow as they fill (`crate::texheap`). Near it they stop
//! growing, and the kept side is dropped least recently kept first until
//! the heaps' free space is the budget's reserve and what the use is past
//! the target less the reserve: `free >= use + reserve - target`, so that
//! what is in use and not free space fits under the target with the
//! reserve, which the next textures take. With the use past the target
//! from other pools that asks for more free space than the reserve, down
//! to nothing kept: a heap all of whose textures went is given back to the
//! system by the allocator. The measure is the heaps' free space and not
//! the system's figure alone, because a dropped texture's piece goes back
//! to its heap and the heap stays while a texture is in it: the memory in
//! use does not fall at once, and dropping while it is above a limit
//! emptied the store (in a driven run with a limit of 15 GB, 3.4 GB of kept
//! textures went in six seconds with the use unchanged, and nothing was
//! kept after). Looked
//! at once a frame, where a texture is kept or a submission is sent
//! ([`submission`]); the bytes dropped count as free until their textures
//! can have gone. Nothing a user holds is dropped. The title's pool count never holds a kept texture: the release
//! counts as before.
//!
//! **Loaded handles.** A third kind beside the two above: a loaded
//! texture's (one whose place constructor is `tex_init_loaded_q`, replaced
//! whole in the front end), from its place to its release. Its bytes come
//! with its resource's physical chunk, read into the arena before the place,
//! so the handle is handed out with them ([`hand_out_loaded`]): they are
//! detiled from a snapshot on a worker or inline on the placing thread,
//! the upload queued with the handle's exchange, and the handle
//! is complete at once and never changes its level set (the mip handles'
//! calls refuse it, counted). Its views are the handle's as for the other
//! kinds. Its texture rests in the shader-read and copy-source states
//! (`crate::texevents::Hosted::for_loaded`): a view and a copy out of it
//! both read it there with no move.
//!
//! The handle lives while the texture's memory field or a resource object
//! of the layer's names it: the field by the front end's word
//! ([`field_names`]: once `tex_create_d3d_resource` returned, and at the
//! replaced `tex_release`), an object from its making at the handle
//! ([`object_asked`], `crate::resource` `at_handle`: its texture is the
//! handle's, which a list moves for a use its resting state does not hold
//! and back before it closes, `HostList::own_use`) to its last Release
//! ([`object_gone`]). One that nothing names when the field is first said
//! is released there, counted.
//!
//! A CPU reader's image of a level ([`level_image`]) is made when it
//! asks, since which textures are read is known only then: from the
//! upload memory while the upload has not gone to the queue, else by a copy
//! on the card into a read-back buffer that the asking thread waits for. A
//! texture with an object is refused there (said): its state between lists
//! is the title's lists' to change. The linear CPU row reader instead
//! needs the original placed bytes, including padding. [`memory_start`]
//! uses a bounded prefix saved at placement until a resource object can
//! change it, then falls back to rebuilding from the level images.
//!
//! The arena pages that hold nothing but loaded textures' bytes are given
//! up at the end of the place ([`placed_pages`], `crate::streamed::placed`):
//! the ranges handed out on the placing thread are noted until then.
//!
//! **Premises.** What the design takes from the title and could be wrong is
//! counted and said once per kind in every build, with the counts in the
//! periodic line ([`line`]): a handle not known, or used after its release;
//! a view or object of another description than the handle's; bytes
//! landing past a buffer, at a handle, or twice in a buffer (requests that
//! overlap); a buffer never completed (a view naming levels whose
//! reads have not landed, a release with reads still to land, a read that
//! failed); a level's place in the layout disagreeing with a read's or a
//! loaded texture's bytes or size; a read with no change open; a handle of
//! one kind used as the other; an object at a loaded handle in a layout
//! that writes, or mapped; a texture view or object in a resource's chunk
//! of the streaming arena;
//! a CPU reader's texture with an object; a level not read back; pages the
//! system would not take back; of the kept textures: a mip texture with no
//! name; a name found with another description than the change's (the name
//! does not name one texture); a read made for a change answered from the
//! store; levels detiled again that differ from what filled the found
//! texture (`LARP_KEPT_CHECK`); no budget reported for the card.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};

use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::View;
use crate::texevents::{Hosted, Shape};

/// The bit every handle has set and no address has.
pub const HANDLE: u64 = 1 << 62;

/// Whether `value`, read where the title keeps a texture's memory, is a
/// handle (of this module's making or not: [`view`] and the others count one
/// they do not know).
pub const fn is_handle(value: u64) -> bool {
    value & HANDLE != 0
}

/// Bits of a handle's index, and of its generation above it.
const INDEX_BITS: u32 = 24;
const GENERATION_BITS: u32 = 16;
/// The bits of a handle a view's record carries (`crate::descriptor`).
pub(crate) const RECORD_BITS: u32 = INDEX_BITS + GENERATION_BITS;
const RECORD_MASK: u64 = (1 << RECORD_BITS) - 1;

fn handle_of(index: u32, generation: u16) -> u64 {
    HANDLE | u64::from(generation) << INDEX_BITS | u64::from(index)
}

/// The index and generation of `value`, if it has a handle's shape.
fn parts(value: u64) -> Option<(u32, u16)> {
    if !is_handle(value) || value & !(HANDLE | RECORD_MASK) != 0 {
        return None;
    }
    Some(((value & ((1 << INDEX_BITS) - 1)) as u32, (value >> INDEX_BITS) as u16))
}

/// The bits a view's record carries for `value` (a handle where a view's
/// address was): a value of another shape is recorded with generation 0,
/// which no handle has.
pub(crate) fn to_record(value: u64) -> u64 {
    match parts(value) {
        Some(_) => value & RECORD_MASK,
        None => value & ((1 << INDEX_BITS) - 1),
    }
}

/// The handle a view's record names by [`to_record`]'s bits.
pub(crate) fn from_record(bits: u64) -> u64 {
    HANDLE | bits & RECORD_MASK
}

/// What a handle stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A level set read whole into a range of its own (the title's fresh
    /// range): the levels from `first` on, laid out from offset 0.
    Whole,
    /// A texture's in-place memory: every level at its place in the full
    /// layout, per slice, of which the levels from `first` on are resident.
    InPlace,
}

/// A range the title asks for.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub kind: Kind,
    /// The title's texinfo (its address: a name for the diagnostics).
    pub texinfo: usize,
    /// The class's key (the class table entry's first qword).
    pub class: u64,
    /// The console description of the class's full texture, as the title's
    /// `tex_desc_to_d3d_desc_thunk(class + 8, bind 8, allow_swizzle 1)`
    /// writes it and as the title's views of the texture carry it.
    pub desc: [u32; 14],
    /// The first title level (of `desc`'s levels) the range will hold when
    /// its reads have landed.
    pub first: u32,
    /// The bytes the title asked its allocator for.
    pub size: u64,
    /// The title's CPU reads this texture's finest level
    /// ([`cpu_image`]): a plain image of level 0 is kept when it is detiled.
    pub cpu_read: bool,
    /// A whole range whose bytes are the image of the description shifted
    /// to start at `first` (width and height halved `first` times, `first`
    /// levels fewer), not a prefix of the full description's image: the
    /// title's cube view of a whole range (`desc_rewrite_texture_srv_mip_range`
    /// 0x144ECC6C6), whose faces lie one such image apart.
    pub shifted: bool,
    /// What names its content but the first level ([`Name`]); none where
    /// the front end found no file record for the texinfo.
    pub content: Option<Content>,
}

/// A mip texture's content but its first level: the hash of its mip file's
/// path (the file record's +36) and the texinfo's index in that file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Content {
    pub path: u32,
    pub index: u32,
}

/// What names a mip handle's texture: its content and the first title level
/// it holds (module comment, "Kept textures").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Name {
    path: u32,
    index: u32,
    first: u32,
}

/// With [`kept_check`]: a hash of the detiled bytes of each (level, slice)
/// piece of a texture, with the kind and `shifted` of the handle whose read
/// brought it.
type Hashes = BTreeMap<(u32, u32), (u64, Kind, bool)>;

/// A change of a handle's level set ([`hand_out`], [`set_levels`]).
struct Change {
    /// Its number in the handle's changes.
    id: u64,
    /// The first title level the handle holds once it is complete.
    first: u32,
    /// The title levels it brings, `[from, to)`: those the handle did not
    /// hold before it (none for a drop).
    new: (u32, u32),
    /// The texture of its levels; none where the layout library does not
    /// know the description, or the host makes no such texture.
    shape: Option<Arc<Shape>>,
    hosted: Option<Arc<Hosted>>,
    /// Its buffers not yet landed and detiled.
    open: u32,
    issued: bool,
    /// The new levels' pieces detiled from its buffers, (level, slice).
    done: BTreeSet<(u32, u32)>,
    /// The name of its texture, if the handle's content has one.
    name: Option<Name>,
    /// Its texture was found in the store ([`Store::find`]): the change is
    /// one of its users and reads nothing (but with [`kept_check`]); with
    /// the texture's hashes.
    found: bool,
    found_hashes: Option<Arc<Hashes>>,
    /// With [`kept_check`]: the hashes of the pieces its reads brought.
    hashes: Hashes,
}

/// A handle's record.
struct Record {
    range: Range,
    /// `range.desc` as the views' descriptions are compared
    /// (`crate::resource::placed_desc_key`).
    key: [u32; 14],
    /// The texture the handle shows (the registry's entry at the handle):
    /// its first title level, shape and texture. None before the first
    /// change is complete.
    shown: Option<(u32, Arc<Shape>, Arc<Hosted>)>,
    /// The name under which the store has the texture shown, if it is the
    /// store's (the handle is one of its users); whether it holds every
    /// piece of its levels; with [`kept_check`], its pieces' hashes.
    shown_name: Option<Name>,
    shown_whole: bool,
    shown_hashes: Option<Arc<Hashes>>,
    /// The first level of the last change opened.
    target: u32,
    /// Changes not complete, oldest first.
    changes: VecDeque<Change>,
    next_change: u64,
    /// With `range.cpu_read`: level 0's slices detiled so far, and the
    /// image once they all are.
    cpu_slices: BTreeMap<u32, Vec<u8>>,
    cpu_image: Option<CpuImage>,
    /// A loaded handle's own ([`hand_out_loaded`]); none for a mip handle.
    /// A loaded handle's `range` is its texture as one load: the texture
    /// object for the texinfo, no class, kind [`Kind::Whole`] from level 0,
    /// its bytes' size; it has no changes, and shows its one texture from
    /// its hand-out on.
    loaded: Option<Box<Loading>>,
}

/// A transient buffer: the destination of one read of a handle.
struct Buffer {
    handle: u64,
    /// The change it was asked for; none: its bytes are dropped (a handle
    /// not known, or with no change open).
    change: Option<u64>,
    /// Its place in the range's image (from the value of the memory field).
    offset: u64,
    /// Its bytes: the map's reference, given up when every byte has landed
    /// (module comment, "Release").
    memory: Arc<Memory>,
    /// The pieces said landed ([`landed`]): disjoint ranges from its start,
    /// start to end, those that meet or touch joined; the bytes they cover;
    /// whether a request into it failed.
    landed: BTreeMap<usize, usize>,
    covered: usize,
    failed: bool,
    /// With [`kept_check`], a read of a change answered from the store:
    /// what its bytes are compared with.
    check: Option<Box<Check>>,
}

/// A transient buffer's bytes, freed with the last reference to them: the
/// map's, and one per storage request that names memory in them, from the
/// request's enqueue to its end ([`Hold`]).
///
/// With the pool ([`read_pool`], `LARP_MIPS_READ_POOL`, default on) the bytes
/// are a block of a power-of-two size class, taken from the blocks earlier
/// buffers gave back where there is one, and given back to them at the end
/// (up to [`POOL_BYTES`]); reused blocks need no clearing: the storage queue writes
/// every byte of a request's destination, those its decode does not reach
/// as zeros (`larp_hle` dstorage `into_destination`), and a buffer is read
/// only once every byte of it has landed from requests that did not fail.
/// The read's thread then neither zeroes nor faults pages in (14 ms in one
/// frame of a trace, under the handles' lock). Off: zeroed bytes of their
/// own, freed at the end, as before.
struct Memory {
    at: *mut u8,
    len: usize,
    /// The block's size: a class's ([`class_of`]) for a pooled one, else
    /// `len`.
    cap: usize,
    pooled: bool,
}

// SAFETY: plain heap memory, written by the storage workers through their
// requests' destinations (each request its own bytes) and read by the
// detiling once every byte has landed.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

/// The alignment of a buffer's bytes.
const MEMORY_ALIGN: usize = 64;
/// The smallest size class of the pool: 4 KiB.
const POOL_MIN_SHIFT: u32 = 12;
/// The classes, 4 KiB to 2 GiB; a larger buffer is not pooled.
const POOL_CLASSES: usize = 20;
/// The most bytes the pool keeps for later buffers.
const POOL_BYTES: usize = 128 << 20;

/// The class of a buffer of `len` bytes and its block's size; None past
/// the largest.
fn class_of(len: usize) -> Option<(usize, usize)> {
    let cap = len.max(1).checked_next_power_of_two()?.max(1 << POOL_MIN_SHIFT);
    let class = (cap.trailing_zeros() - POOL_MIN_SHIFT) as usize;
    (class < POOL_CLASSES).then_some((class, cap))
}

/// Blocks given back, by class (their addresses), and their bytes.
struct Pool {
    free: [Vec<usize>; POOL_CLASSES],
    bytes: usize,
}

impl Pool {
    const fn new() -> Pool {
        Pool { free: [const { Vec::new() }; POOL_CLASSES], bytes: 0 }
    }

    /// A block of `class` given back before.
    fn take(&mut self, class: usize, cap: usize) -> Option<usize> {
        let at = self.free.get_mut(class)?.pop()?;
        self.bytes -= cap;
        Some(at)
    }

    /// Keeps the block at `at` of `class` for a later buffer; false (the
    /// caller frees it) when the pool holds [`POOL_BYTES`] already.
    fn give(&mut self, class: usize, cap: usize, at: usize) -> bool {
        if self.bytes + cap > POOL_BYTES {
            return false;
        }
        let Some(free) = self.free.get_mut(class) else { return false };
        free.push(at);
        self.bytes += cap;
        true
    }
}

static POOL: Mutex<Pool> = Mutex::new(Pool::new());
/// Buffers given a block from the pool, and given one of their own
/// (diagnostics).
static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MISSES: AtomicU64 = AtomicU64::new(0);

/// Whether read buffers come from the pool ([`Memory`]).
fn read_pool() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_MIPS_READ_POOL", "pooled mip read buffers")
}

impl Memory {
    /// `len` bytes (not 0) for a read: a pooled block ([`read_pool`]) or
    /// zeroed bytes of their own. Call with no lock of this module's held.
    fn for_read(len: usize) -> Arc<Memory> {
        if read_pool()
            && let Some((class, cap)) = class_of(len)
        {
            let reused = POOL.lock().unwrap_or_else(|e| e.into_inner()).take(class, cap);
            let at = match reused {
                Some(at) => {
                    POOL_HITS.fetch_add(1, Relaxed);
                    at as *mut u8
                }
                None => {
                    POOL_MISSES.fetch_add(1, Relaxed);
                    let layout = std::alloc::Layout::from_size_align(cap, MEMORY_ALIGN).expect("a class's layout");
                    // SAFETY: a layout of non-zero size.
                    let at = unsafe { std::alloc::alloc_zeroed(layout) };
                    if at.is_null() {
                        std::alloc::handle_alloc_error(layout);
                    }
                    at
                }
            };
            let n = POOL_HITS.load(Relaxed) + POOL_MISSES.load(Relaxed);
            if n.is_power_of_two() && n >= 1024 {
                tracing::debug!(
                    hits = POOL_HITS.load(Relaxed),
                    misses = POOL_MISSES.load(Relaxed),
                    "mips: read buffers from the pool"
                );
            }
            return Arc::new(Memory { at, len, cap, pooled: true });
        }
        Memory::zeroed(len)
    }

    /// `len` zeroed bytes.
    fn zeroed(len: usize) -> Arc<Memory> {
        let layout = std::alloc::Layout::from_size_align(len.max(1), MEMORY_ALIGN).expect("a buffer's layout");
        // SAFETY: a layout of non-zero size.
        let at = unsafe { std::alloc::alloc_zeroed(layout) };
        if at.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Arc::new(Memory { at, len, cap: len.max(1), pooled: false })
    }

    /// The bytes, to read.
    ///
    /// # Safety
    /// Every byte has landed: no request writes them but one that brings
    /// bytes already landed again (said, [`OUTSIDE`]).
    unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: the allocation lives as long as self. The caller guarantees completion.
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // No request holds the bytes any more (this was the last reference):
        // a pooled block goes back for a later buffer.
        if self.pooled
            && let Some((class, cap)) = class_of(self.len)
            && POOL.lock().unwrap_or_else(|e| e.into_inner()).give(class, cap, self.at as usize)
        {
            return;
        }
        let layout = std::alloc::Layout::from_size_align(self.cap, MEMORY_ALIGN).expect("a buffer's layout");
        // SAFETY: the block `for_read` or `zeroed` allocated with this layout,
        // freed only here.
        unsafe { std::alloc::dealloc(self.at, layout) };
    }
}

/// What a storage request whose destination lies in a transient buffer
/// holds, from its enqueue ([`destination`]) to its end ([`landed`], or the
/// request dropped unrun): the buffer's memory, and the bytes of it the
/// request writes, `[from, from + len)` from its start.
pub struct Hold {
    memory: Arc<Memory>,
    from: usize,
    len: usize,
}

/// A read made only for [`kept_check`]: the found texture and what filled
/// it, and what the read brings had the change not been found.
struct Check {
    name: Name,
    key: [u32; 14],
    kind: Kind,
    shifted: bool,
    first: u32,
    new: (u32, u32),
    shape: Arc<Shape>,
    hosted: Arc<Hosted>,
    expected: Option<Arc<Hashes>>,
}

/// An index of handles: its next handle's generation and its record.
struct Slot {
    generation: u16,
    record: Option<Record>,
}

#[derive(Default)]
pub(crate) struct Mips {
    slots: Vec<Slot>,
    free: VecDeque<u32>,
    /// By the address of their bytes.
    buffers: BTreeMap<usize, Buffer>,
    store: Store,
}

static MIPS: Mutex<Option<Mips>> = Mutex::new(None);

fn with_mips<R>(f: impl FnOnce(&mut Mips) -> R) -> R {
    let mut g = MIPS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Mips::default))
}

/// Buffers registered and not landed: with none, a request's destination
/// is title memory, with no look at the map ([`destination`]).
static BUFFERS: AtomicU64 = AtomicU64::new(0);

/// What a drain puts on the queue for the handles (`Host::texture_send`),
/// in the order queued.
pub(crate) enum Op {
    /// Detiled levels into a change's texture: per subresource, the
    /// footprint of its bytes in `buffer`.
    Upload { into: Arc<Hosted>, buffer: ID3D12Resource, copies: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> },
    /// Raw tiled bytes detiled by compute into a copy-ready footprint.
    GpuUpload { into: Arc<Hosted>, subresource: u32, prepared: crate::detile_gpu::Prepared },
    /// Levels a change keeps, from the texture the handle showed into the
    /// change's: (source subresource, destination subresource).
    Copy { from: Arc<Hosted>, into: Arc<Hosted>, subresources: Vec<(u32, u32)> },
    /// `hosted` is the handle's texture from now on: the copies before
    /// this go ahead of the submission whose drain has it, and the slots
    /// showing the handle are made again after them.
    Shows { handle: u64, hosted: Arc<Hosted> },
}
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Op {}

static OPS: Mutex<Vec<Op>> = Mutex::new(Vec::new());

fn queue(ops: impl IntoIterator<Item = Op>) {
    OPS.lock().unwrap_or_else(|e| e.into_inner()).extend(ops);
}

/// What waits for the submission about to start, in order.
pub(crate) fn take() -> Vec<Op> {
    std::mem::take(&mut *OPS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The record of `handle`, or the premise its use breaks: not of a
/// handle's shape or never handed out ([`UNKNOWN`]), released ([`STALE`]).
fn record(m: &mut Mips, handle: u64) -> Result<&mut Record, usize> {
    record_in(&mut m.slots, handle)
}

/// [`record`], in the handles' slots alone (beside the store).
fn record_in(slots: &mut [Slot], handle: u64) -> Result<&mut Record, usize> {
    let (index, generation) = parts(handle).ok_or(UNKNOWN)?;
    let slot = slots.get_mut(index as usize).ok_or(UNKNOWN)?;
    if generation == 0 {
        return Err(UNKNOWN);
    }
    if slot.generation != generation {
        return Err(STALE);
    }
    slot.record.as_mut().ok_or(STALE)
}

/// Opens a change of `r` to the levels from `first` on, bringing `new`:
/// with the store's texture of its name if it has one (no read), else a
/// texture of its own.
fn open_change(store: &mut Store, r: &mut Record, first: u32, new: (u32, u32)) {
    let shape = crate::texevents::handle_shape(&r.key, first);
    let name = r.range.content.filter(|_| !r.range.cpu_read).map(|c| Name { path: c.path, index: c.index, first });
    let found = match (&shape, name) {
        (Some(_), Some(name)) => store.find(name, &r.key, r.range.texinfo),
        _ => None,
    };
    let (hosted, found, found_hashes) = match found {
        Some((hosted, hashes)) => (Some(hosted), true, hashes),
        None => {
            let h = shape.as_deref().and_then(Hosted::for_handle);
            // Pre-create the D3D12 host texture on `larp-mips-textures` immediately
            // while dstorage reads + detiles (5-20 ms head start) so Host::mips_send
            // does not stall on D3D12MA::CreateResource (larpcity #3092).
            if let Some(ref hosted) = h {
                made_ahead(hosted);
            }
            (h, false, None)
        }
    };
    if shape.is_none() {
        premise(PLACE, || {
            format!(
                "the layout library knows no console layout of texinfo {:#x}'s description (class {:#x}): its levels \
                 are not uploaded",
                r.range.texinfo, r.range.class
            )
        });
    }
    let id = r.next_change;
    r.next_change += 1;
    r.target = first;
    r.changes.push_back(Change {
        id,
        first,
        new,
        shape,
        hosted,
        open: 0,
        issued: false,
        done: BTreeSet::new(),
        name,
        found,
        found_hashes,
        hashes: Hashes::new(),
    });
}

/// The levels of `r`'s description.
fn levels_of(r: &Record) -> u32 {
    crate::texevents::handle_shape(&r.key, 0).map_or(0, |s| s.layout().desc.mips)
}

/// A handle for `range`, with a host texture of its levels being filled: the
/// change is open until [`issued`]. Never 0.
pub fn hand_out(range: &Range) -> u64 {
    add(if range.kind == Kind::Whole { HANDED_WHOLE } else { HANDED_IN_PLACE }, 1);
    let key = crate::resource::placed_desc_key(&range.desc);
    if range.content.is_none() && !range.cpu_read {
        let texinfo = range.texinfo;
        premise(KEPT_UNNAMED, || format!("texinfo {texinfo:#x} handed out with no name: its textures are not kept"));
    }
    let mut record = Record {
        range: *range,
        key,
        shown: None,
        shown_name: None,
        shown_whole: false,
        shown_hashes: None,
        target: range.first,
        changes: VecDeque::new(),
        next_change: 0,
        cpu_slices: BTreeMap::new(),
        cpu_image: None,
        loaded: None,
    };
    let mips = levels_of(&record);
    with_mips(|m| {
        open_change(&mut m.store, &mut record, range.first, (range.first, mips.max(range.first)));
        insert(m, record)
    })
}

/// `record` under a handle of its own: [`HANDLE`] (no record's) when every
/// index is in use.
fn insert(m: &mut Mips, record: Record) -> u64 {
    let index = match m.free.pop_front() {
        Some(i) => i,
        None if m.slots.len() < 1 << INDEX_BITS => {
            m.slots.push(Slot { generation: 1, record: None });
            m.slots.len() as u32 - 1
        }
        None => {
            premise(UNKNOWN, || "every handle index is in use: a handle of no record is handed out".into());
            let_go(&mut m.store, &record);
            return HANDLE;
        }
    };
    let slot = &mut m.slots[index as usize];
    slot.record = Some(record);
    handle_of(index, slot.generation)
}

/// The record of a mip handle, or the premise its use breaks ([`record`]'s,
/// or [`OTHER_KIND`] for a loaded handle).
fn mip_record(m: &mut Mips, handle: u64) -> Result<&mut Record, usize> {
    record(m, handle).and_then(|r| if r.loaded.is_some() { Err(OTHER_KIND) } else { Ok(r) })
}

/// `handle`'s record goes and its index is free: a handle used from now on
/// names no record. Its registry entry leaves with it
/// (`crate::texevents::handle_released`, under the handles' lock: a change
/// that completes on a worker finds the record gone, and shows nothing at
/// the handle again).
fn free(m: &mut Mips, handle: u64) {
    let Some((index, _)) = parts(handle) else { return };
    let Some(slot) = m.slots.get_mut(index as usize) else { return };
    slot.record = None;
    slot.generation = slot.generation.wrapping_add(1).max(1);
    m.free.push_back(index);
    crate::texevents::handle_released(handle);
}

// A volume read must supply the entire suffix if a failed or queued change
// could leave a gap between the requested delta and the shown levels.
fn level_delta(r: &Record, first: u32) -> (u32, u32) {
    let before = r.target;
    if first < before
        && r.key[0] == D3D12_RESOURCE_DIMENSION_TEXTURE3D.0 as u32
        && (!r.shown_whole
            || r.shown.as_ref().is_none_or(|(base, ..)| *base > before)
            || r.changes.iter().any(|c| c.first > before))
    {
        return (first, levels_of(r).max(first));
    }
    (first, before.max(first))
}

// A complete, unshifted 2D read can replace missing retained mips or slices.
// Keep the normal delta until all replacement pieces have landed.
fn read_levels(r: &Record, c: &Change, shape: &Shape, offset: u64, len: usize) -> (u32, u32) {
    let layout = shape.layout();
    if offset == 0
        && len as u64 >= layout.size
        && r.range.kind == Kind::InPlace
        && !r.range.shifted
        && !c.found
        && c.new.0 < c.new.1
        && c.new.1 < layout.desc.mips
        && layout.desc.dimension == larp_formats::texture::Dimension::Tex2d
        && (!r.shown_whole
            || r.shown.as_ref().is_none_or(|(base, ..)| *base > c.new.1)
            || r.changes.front().is_some_and(|front| front.id != c.id))
    {
        return (c.first, layout.desc.mips);
    }
    c.new
}

fn missing_pieces(done: &BTreeSet<(u32, u32)>, (first, end): (u32, u32), slices: u32) -> usize {
    (first..end)
        .flat_map(|level| (0..slices).map(move |slice| (level, slice)))
        .filter(|p| !done.contains(p))
        .count()
}

fn record_pieces(c: &mut Change, new: (u32, u32), slices: u32, pieces: Vec<(u32, u32)>) {
    c.done.extend(pieces);
    if new.1 > c.new.1 && missing_pieces(&c.done, new, slices) == 0 {
        c.new = new;
    }
}

/// The in-place handle's level set becomes the levels from `first` on
/// (fewer than it holds: a growth, whose new levels' reads follow; more: a
/// drop, with no read). The change is open until [`issued`]; the handle
/// shows its levels as before until the change is complete. A change may be
/// opened while an earlier one of the handle still waits for its reads: they
/// complete in the order they were opened.
pub fn set_levels(handle: u64, first: u32) {
    with_mips(|m| {
        if let Err(kind) = mip_record(m, handle).map(|_| ()) {
            return premise(kind, || format!("set_levels({handle:#x}, {first})"));
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return };
        let before = r.target;
        add(if first < before { GROWN } else { SHRUNK }, 1);
        let delta = level_delta(r, first);
        open_change(&mut m.store, r, first, delta);
    });
}

/// Whether the front end makes the storage reads of the handle's open
/// change: not for one whose texture was found in the store (but with
/// [`kept_check`], which reads it to compare). A handle not known reads, as
/// before ([`read_into`] counts it).
pub fn wants_reads(handle: u64) -> bool {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => kept_check() || !r.changes.back().is_some_and(|c| !c.issued && c.found),
        Err(_) => true,
    })
}

/// The front end made no read of `len` bytes for a change answered from
/// the store (counted).
pub fn not_read(len: u64) {
    add(READS_SAVED, 1);
    add(READ_BYTES_SAVED, len);
}

/// The destination of one read of the handle's open change: real memory of
/// `len` bytes, for the bytes the title's memory held from `offset` (from
/// the value of the memory field) on. The title's read is issued with this
/// address; the bytes that land in it are this module's. Never null: for a
/// handle not known, or with no open change, the bytes are dropped when they
/// have landed (counted, said once).
pub fn read_into(handle: u64, offset: u64, len: u64) -> *mut u8 {
    if len == 0 {
        return std::ptr::NonNull::<u8>::dangling().as_ptr();
    }
    add(READS, 1);
    add(READ_BYTES, len);
    // Made before the handles' lock is taken: other threads wait for that.
    let memory = Memory::for_read(len as usize);
    with_mips(|m| {
        let mut check = None;
        let change = match mip_record(m, handle) {
            Err(kind) => {
                premise(kind, || format!("read_into({handle:#x}, {offset:#x}, {len:#x})"));
                None
            }
            Ok(r) => {
                if offset.saturating_add(len) > r.range.size {
                    let size = r.range.size;
                    premise(PLACE, || {
                        format!("a read {offset:#x}+{len:#x} of handle {handle:#x} runs past its range of {size:#x} bytes")
                    });
                }
                let (key, kind, shifted) = (r.key, r.range.kind, r.range.shifted);
                match r.changes.back_mut().filter(|c| !c.issued) {
                    // A change answered from the store: read only for the
                    // check, which the change does not wait for.
                    Some(c) if c.found => {
                        if let (true, Some(name), Some(shape), Some(hosted)) =
                            (kept_check(), c.name, c.shape.clone(), c.hosted.clone())
                        {
                            check = Some(Box::new(Check {
                                name,
                                key,
                                kind,
                                shifted,
                                first: c.first,
                                new: c.new,
                                shape,
                                hosted,
                                expected: c.found_hashes.clone(),
                            }));
                        } else {
                            premise(KEPT_READ, || {
                                format!("read_into({handle:#x}, {offset:#x}, {len:#x}) of a change answered from the store")
                            });
                        }
                        None
                    }
                    Some(c) => {
                        c.open += 1;
                        Some(c.id)
                    }
                    None => {
                        premise(NO_CHANGE, || format!("read_into({handle:#x}, {offset:#x}, {len:#x}) with no change open"));
                        None
                    }
                }
            }
        };
        let at = memory.at;
        m.buffers.insert(
            at as usize,
            Buffer { handle, change, offset, memory, landed: BTreeMap::new(), covered: 0, failed: false, check },
        );
        BUFFERS.fetch_add(1, Relaxed);
        at
    })
}

/// Every read of the handle's open change has been asked for
/// ([`read_into`]): the change is complete when they have all landed, at
/// once if there is none.
pub fn issued(handle: u64) {
    with_mips(|m| {
        if let Err(kind) = mip_record(m, handle).map(|_| ()) {
            return premise(kind, || format!("issued({handle:#x})"));
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return };
        match r.changes.iter_mut().rev().find(|c| !c.issued) {
            Some(c) => c.issued = true,
            None => return premise(NO_CHANGE, || format!("issued({handle:#x}) with no change open")),
        }
        advance(&mut m.store, handle, r);
    });
}

/// Whether a read into the handle is still to land (the title's question
/// before it releases or drops: `tex_mip_release_ready_q`,
/// `tex_mip_drop_ready_q` are true when this is false).
pub fn reads_pending(handle: u64) -> bool {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => r.changes.iter().any(|c| c.open > 0),
        Err(kind) => {
            premise(kind, || format!("reads_pending({handle:#x})"));
            false
        }
    })
}

/// The handle is the title's no longer. Its texture is freed when no
/// submission in flight can read it and no slot shows it.
pub fn release(handle: u64) {
    with_mips(|m| {
        let pending = match mip_record(m, handle) {
            Ok(r) => r.changes.iter().any(|c| c.open > 0),
            Err(kind) => return premise(kind, || format!("release({handle:#x})")),
        };
        if pending {
            premise(UNLANDED, || format!("handle {handle:#x} released with reads still to land (dropped as they land)"));
        }
        add(RELEASED, 1);
        if let Ok(r) = record_in(&mut m.slots, handle) {
            let_go(&mut m.store, r);
        }
        free(m, handle);
    });
}

/// The store's textures `r` uses (its found changes', the one it shows) are
/// let go: those no other user holds are kept ([`Store::release`]).
fn let_go(store: &mut Store, r: &Record) {
    for c in r.changes.iter().filter(|c| c.found) {
        if let (Some(name), Some(hosted)) = (c.name, &c.hosted) {
            store.release(name, hosted);
        }
    }
    if let (Some(name), Some((_, _, hosted))) = (r.shown_name, &r.shown) {
        store.release(name, hosted);
    }
}

/// The title's view write for a texture whose memory field is a handle: the
/// arguments of the console's device method 0x230 as the title's view writer
/// built them (`resource` the texture's description, `desc` the view's, with
/// the handle where the address was: words 10 and 11), and the slot. The
/// slot is made at the next submission after the texture's copies; a handle
/// with no texture yet, or not known, gets a null slot.
///
/// # Safety
/// `resource` and `desc` are readable for the call; `slot` is a descriptor
/// slot the title owns, or 0.
pub unsafe extern "system" fn view(resource: *const [u32; 14], desc: *const [u32; 16], slot: u64) {
    if resource.is_null() || desc.is_null() {
        premise(UNKNOWN, || "a view of a handle with no description".into());
        return;
    }
    // SAFETY: the caller's descriptions.
    let (resource, desc) = unsafe { (resource.read_unaligned(), desc.read_unaligned()) };
    view_of(&resource, &desc, slot, false);
}

/// [`view`], also for device method 0x230 called with a handle
/// (`via_device`: a view writer the front end does not replace; counted).
pub(crate) fn view_of(resource: &[u32; 14], desc: &[u32; 16], slot: u64, via_device: bool) {
    let _zone = larp_tracy::zone_fine!("mips: a view of a handle");
    let handle = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    add(if via_device { VIEWS_DEVICE } else { VIEWS }, 1);
    let first = crate::resource::first_mip(desc);
    with_mips(|m| match record(m, handle) {
        Err(kind) => premise(kind, || format!("a view of {handle:#x} at slot {slot:#x}")),
        Ok(r) => {
            if crate::resource::placed_desc_key(resource) != r.key {
                let (texinfo, class) = (r.range.texinfo, r.range.class);
                premise(OTHER_DESC, || {
                    format!(
                        "a view of handle {handle:#x} (texinfo {texinfo:#x}, class {class:#x}) with description \
                         {resource:x?}, not the handle's {:x?}",
                        r.key
                    )
                });
            }
            // Levels below those shown that a change still on its way
            // brings: the title swapped them in before their reads landed.
            if let Some((shown, ..)) = r.shown
                && first < shown
                && r.changes.iter().any(|c| c.first <= first)
            {
                premise(UNLANDED, || {
                    format!("a view of handle {handle:#x} from level {first}, whose reads have not all landed (shown from {shown})")
                });
            }
        }
    });
    if slot != 0 {
        crate::descriptor::write_mip_view(slot, View::Placed(false, *resource, *desc));
    }
}


/// Where a storage request's destination `[at, at + len)` lies.
pub enum Destination {
    /// In title memory (none of this module's).
    Title,
    /// Inside a transient buffer ([`read_into`]): written there, in the
    /// memory the hold keeps until the request has ended ([`landed`]).
    Buffer(Hold),
    /// At a handle, or partly inside a buffer: no memory to write (counted,
    /// said once).
    Refused,
}

/// Where the storage queue writes a request's bytes, asked when the request
/// is enqueued and kept with it to its end (`larp_hle` dstorage
/// `enqueue_request`, `into_destination`, [`landed`]): from then on the
/// request names the memory, so a buffer's memory is held from then on.
pub fn destination(at: usize, len: usize) -> Destination {
    if is_handle(at as u64) {
        premise(OUTSIDE, || format!("a read names {at:#x}+{len:#x}: a handle, as its destination"));
        return Destination::Refused;
    }
    if BUFFERS.load(Relaxed) == 0 {
        return Destination::Title;
    }
    let end = at.saturating_add(len);
    let found = with_mips(|m| {
        let before = m.buffers.range(..=at).next_back().filter(|&(&a, b)| a + b.memory.len > at);
        let after = m.buffers.range(at..end).next().filter(|&(&a, _)| a > at);
        match (before, after) {
            (Some((&a, b)), None) if end <= a + b.memory.len => {
                Some(Destination::Buffer(Hold { memory: b.memory.clone(), from: at - a, len }))
            }
            (None, None) => Some(Destination::Title),
            _ => None,
        }
    });
    found.unwrap_or_else(|| {
        premise(OUTSIDE, || format!("a read into {at:#x}+{len:#x} runs past a mip handle's buffer"));
        Destination::Refused
    })
}

/// Adds `[from, to)` to `landed` (a buffer's pieces landed: disjoint ranges,
/// start to end), joined with those it meets or touches: the bytes it adds
/// to those covered, and whether it meets bytes already landed.
fn cover(landed: &mut BTreeMap<usize, usize>, from: usize, to: usize) -> (usize, bool) {
    let joined: Vec<(usize, usize)> =
        landed.range(..=to).rev().take_while(|&(_, &end)| end >= from).map(|(&s, &e)| (s, e)).collect();
    let (mut start, mut end, mut before, mut twice) = (from, to, 0, false);
    for (s, e) in joined {
        landed.remove(&s);
        twice |= s < to && e > from;
        before += e - s;
        start = start.min(s);
        end = end.max(e);
    }
    landed.insert(start, end);
    (end - start - before, twice)
}

/// A storage request into `into` ended, `ok` or failed (`larp_hle`
/// dstorage, on the worker, before the status entry after it is written).
/// If that lies in a transient buffer, the bytes it names are landed; the
/// buffer whose every byte has then landed is detiled here and its uploads
/// queued, and the changes this completes are completed here. The request's
/// hold on the buffer's memory goes at the end.
pub fn landed(into: Destination, ok: bool) {
    let Destination::Buffer(hold) = into else { return };
    if hold.len == 0 {
        return;
    }
    // The buffer, once all its bytes have landed, with what its change
    // needs for the detiling (or, a read for the check, the found texture).
    enum Work {
        Change { id: u64, shape: Arc<Shape>, hosted: Arc<Hosted>, new: (u32, u32), cpu: bool, image: Image, origin: (Kind, bool) },
        Check(Box<Check>, Image),
    }
    type Image = Option<(Option<larp_formats::texture::Layout>, u32)>;
    let complete = with_mips(|m| {
        // The hold keeps the memory, so no other buffer starts at its
        // address: the entry there, if any, is the hold's buffer. None: every
        // byte of it had landed before, all this request's among them.
        let start = hold.memory.at as usize;
        let (from, len) = (hold.from, hold.len);
        let Some(b) = m.buffers.get_mut(&start) else {
            premise(OUTSIDE, || {
                format!("a request of {len:#x} bytes at {from:#x} of a buffer at {start:#x} landed after all its bytes had")
            });
            return None;
        };
        let size = b.memory.len;
        if from + len > size {
            // (Not by `destination`, which refuses it: its bytes are not
            // counted.)
            let handle = b.handle;
            premise(OUTSIDE, || {
                format!("a request of {len:#x} bytes at {from:#x} of handle {handle:#x}'s buffer of {size:#x} runs past it")
            });
            return None;
        }
        let (added, twice) = cover(&mut b.landed, from, from + len);
        b.covered += added;
        b.failed |= !ok;
        if twice {
            let handle = b.handle;
            premise(OUTSIDE, || {
                format!(
                    "a request of {len:#x} bytes at {from:#x} of handle {handle:#x}'s buffer of {size:#x} brings bytes \
                     that had landed (requests that overlap): counted once"
                )
            });
        }
        if b.covered < size {
            return None;
        }
        let mut b = m.buffers.remove(&start)?;
        BUFFERS.fetch_sub(1, Relaxed);
        let handle = b.handle;
        if b.failed {
            premise(UNLANDED, || format!("a read into handle {handle:#x}'s buffer failed: its levels are not uploaded"));
        }
        // A read for the check alone: compared whether the handle lives or
        // not, with no change to wait for it.
        if let Some(check) = b.check.take() {
            if b.failed {
                return None;
            }
            let image = (check.shifted && check.first > 0).then(|| (shifted_layout(&check.key, check.first), check.first));
            return Some((b, Work::Check(check, image)));
        }
        let Ok(r) = record_in(&mut m.slots, handle) else { return None };
        let id = b.change?;
        let cpu = r.range.cpu_read;
        let origin = (r.range.kind, r.range.shifted);
        let i = r.changes.iter().position(|c| c.id == id)?;
        let c = &r.changes[i];
        if let (Some(shape), Some(hosted), false) = (c.shape.clone(), c.hosted.clone(), b.failed) {
            let image = (r.range.shifted && c.first > 0).then(|| (shifted_layout(&r.key, c.first), c.first));
            let new = read_levels(r, c, &shape, b.offset, b.memory.len);
            return Some((b, Work::Change { id, shape, hosted, new, cpu, image, origin }));
        }
        // (Nothing to detile: the change goes on without it.)
        r.changes[i].open -= 1;
        advance(&mut m.store, handle, r);
        None
    });
    let Some((b, work)) = complete else { return };
    let handle = b.handle;
    let shifted_image = |image: Image| match image {
        Some((Some(layout), first)) => Some((layout, first)),
        Some((None, first)) => {
            premise(PLACE, || {
                format!(
                    "the layout library knows no console layout of handle {handle:#x}'s description shifted to level \
                     {first}: its read is detiled by the full one"
                )
            });
            None
        }
        None => None,
    };
    // SAFETY: every byte of it has landed.
    let bytes = unsafe { b.memory.bytes() };
    let (id, d, shape, new, origin) = match work {
        Work::Check(check, image) => {
            let image = shifted_image(image);
            let d = detile(&check.shape, &check.hosted, check.new, b.offset, bytes, false, image.as_ref(), DETILED_BYTES, true, false);
            // (Its upload is not queued: the found texture stays as it is.)
            compare(&check, handle, &d.hashes);
            return;
        }
        Work::Change { id, shape, hosted, new, cpu, image, origin } => {
            let image = shifted_image(image);
            let d = detile(&shape, &hosted, new, b.offset, bytes, cpu, image.as_ref(), DETILED_BYTES, kept_check(), true);
            if d.upload.is_some() || !d.gpu.is_empty() {
                made_ahead(&hosted);
            }
            (id, d, shape, new, origin)
        }
    };
    if d.misplaced {
        let (offset, size) = (b.offset, b.memory.len);
        premise(PLACE, || {
            format!(
                "a read {offset:#x}+{size:#x} of handle {handle:#x} does not hold whole the levels {}..{} it brings where \
                 the layout puts them (size {:#x}, slice size {:#x}, {} slices, {:?}, thick {}, {} samples): what it \
                 does not hold whole is not uploaded",
                new.0,
                new.1,
                shape.layout().size,
                shape.layout().slice_size,
                shape.layout().slices,
                shape.layout().desc.dimension,
                shape.layout().thick,
                shape.layout().desc.samples,
            )
        });
    }
    // The buffer goes here, its bytes in upload memory: the map's reference
    // to its memory with it, which the memory outlives while a request still
    // holds it.
    drop(b);
    with_mips(|m| {
        let Ok(r) = record_in(&mut m.slots, handle) else { return };
        // Queued under the handles' lock, before a completion it allows.
        if let Some(upload) = d.upload {
            queue([upload]);
        }
        queue(d.gpu);
        for (slice, image) in d.cpu {
            r.cpu_slices.insert(slice, image);
        }
        if r.range.cpu_read && r.cpu_image.is_none() {
            r.cpu_image = cpu_image_of(r, &shape);
        }
        let Some(c) = r.changes.iter_mut().find(|c| c.id == id) else { return };
        let layout = shape.layout();
        let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
        record_pieces(c, new, slices, d.done);
        c.hashes.extend(d.hashes.into_iter().map(|(piece, hash)| (piece, (hash, origin.0, origin.1))));
        c.open -= 1;
        advance(&mut m.store, handle, r);
    });
}

/// Help the drain resolve large bursts without waiting for a single
/// worker to create every texture. The drain visits ops front to back,
/// so the helpers work from the back. Hosted::texture uses a OnceLock.
/// The drain still resolves every reference and owns the command order.
/// Adapted from larpcity/larp#5698, including VODKA's GPU detile ops.
pub(crate) fn prepare_burst(ops: &[Op]) {
    const MIN_BATCH: usize = 64;
    if ops.len() < MIN_BATCH {
        return;
    }
    let mut seen = crate::host::FastSet::default();
    let mut pending = Vec::new();
    let mut note = |h: &Arc<Hosted>| {
        if h.made().is_none() && !h.unmade() && seen.insert(Arc::as_ptr(h) as usize) {
            pending.push(h.clone());
        }
    };
    for op in ops.iter().rev() {
        match op {
            Op::Copy { from, into, .. } => {
                note(into);
                note(from);
            }
            Op::GpuUpload { into, .. } | Op::Upload { into, .. } => note(into),
            Op::Shows { hosted, .. } => note(hosted),
        }
    }
    if pending.len() < MIN_BATCH {
        return;
    }

    // One bounded queue per helper. On a small CPU, a full queue or a
    // failed thread start, normal inline resolution covers the remainder.
    static HELPERS: OnceLock<Vec<Ahead<Vec<Arc<Hosted>>>>> = OnceLock::new();
    let helpers = HELPERS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..burst_workers(cpus))
            .filter_map(|_| Ahead::start("larp-mips-burst", 1, |batch: Vec<Arc<Hosted>>| {
                for h in batch {
                    let _ = h.texture(crate::texevents::Maker::Drain);
                }
            }))
            .collect()
    });
    let share = pending.len().div_ceil(helpers.len() + 1);
    for (helper, chunk) in helpers.iter().zip(pending.chunks(share)) {
        let _ = helper.give(chunk.to_vec());
    }
}

fn burst_workers(cpus: usize) -> usize {
    (cpus / 2).saturating_sub(1).min(3)
}

#[test]
fn burst_workers_leave_capacity_for_gameplay_and_the_drain() {
    assert_eq!(burst_workers(1), 0);
    assert_eq!(burst_workers(2), 0);
    assert_eq!(burst_workers(4), 1);
    assert_eq!(burst_workers(6), 2);
    assert_eq!(burst_workers(12), 3);
    assert_eq!(burst_workers(64), 3);
}

/// `LARP_MIPS_PRECREATE` (default ON, read once): make a change's host
/// texture ahead of the drain that needs it, on the maker thread, rather
/// than synchronously on `Host::mips_send`'s thread. Off for an A/B run.
fn mips_precreate_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_precreate_flag(std::env::var("LARP_MIPS_PRECREATE").ok().as_deref());
        if !on {
            tracing::info!("mip textures: not made ahead (LARP_MIPS_PRECREATE)");
        }
        on
    })
}

fn parse_precreate_flag(value: Option<&str>) -> bool {
    value
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
        .unwrap_or(true)
}

/// Has `hosted`'s host texture made ahead of the drain that records its
/// upload (`Host::mips_send`), on one dedicated thread (`Ahead`).
fn made_ahead(hosted: &Arc<Hosted>) {
    if !mips_precreate_enabled() || hosted.made().is_some() || hosted.unmade() || !hosted.give_early() {
        return;
    }
    static MAKER: OnceLock<Option<Ahead<Arc<Hosted>>>> = OnceLock::new();
    let maker = MAKER.get_or_init(|| Ahead::start("larp-mips-textures", EARLY_MOST as usize, make_early));
    let given = maker.as_ref().map_or(Given::Stopped, |maker| maker.give(hosted.clone()));
    if given != Given::Queued {
        add(if given == Given::Full { EARLY_FULL } else { EARLY_NO_THREAD }, 1);
        hosted.not_given_early();
    }
}

fn make_early(hosted: Arc<Hosted>) {
    use crate::texevents::MadeEarly;
    if Arc::strong_count(&hosted) <= 1 {
        add(EARLY_UNHELD, 1);
        hosted.early_dealt_with();
        return;
    }
    if crate::texevents::early_undrained().0 >= EARLY_MOST {
        add(EARLY_HELD_BACK, 1);
        hosted.not_given_early();
        return;
    }
    let made = hosted.make_early();
    add(
        match made {
            MadeEarly::Made => EARLY_MADE,
            MadeEarly::NotMade => EARLY_NOT_MADE,
            MadeEarly::Already => EARLY_ALREADY,
        },
        1,
    );
    hosted.early_dealt_with();
}

const EARLY_MOST: u64 = 512;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Given {
    Queued,
    Full,
    Stopped,
}

struct Ahead<T> {
    to: std::sync::mpsc::SyncSender<T>,
    name: &'static str,
    stop_said: std::sync::atomic::AtomicBool,
}

impl<T: Send + 'static> Ahead<T> {
    fn start(name: &'static str, most: usize, work: impl Fn(T) + Send + 'static) -> Option<Ahead<T>> {
        let (to, from) = std::sync::mpsc::sync_channel::<T>(most);
        let run = move || {
            larp_tracy::thread_name(name);
            let mut panics = 0u64;
            while let Ok(thing) = from.recv() {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(thing))).is_err() {
                    panics += 1;
                    if panics == 1 {
                        tracing::error!("{name}: its work panicked; it goes on with the next (said once; counted)");
                    }
                    add(EARLY_PANICKED, 1);
                }
            }
        };
        match std::thread::Builder::new().name(name.into()).spawn(run) {
            Ok(_) => Some(Ahead { to, name, stop_said: Default::default() }),
            Err(e) => {
                tracing::warn!(error = %e, "{name}: no thread of its own: its work is left undone");
                None
            }
        }
    }

    fn give(&self, thing: T) -> Given {
        match self.to.try_send(thing) {
            Ok(()) => Given::Queued,
            Err(std::sync::mpsc::TrySendError::Full(_)) => Given::Full,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                if !self.stop_said.swap(true, Relaxed) {
                    let name = self.name;
                    tracing::error!("{name}: its thread stopped: its work is left undone from here on (said once)");
                }
                Given::Stopped
            }
        }
    }
}

/// `D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT`.
const PLACEMENT: u64 = 512;

/// What a buffer's detiling made.
struct Detiled {
    upload: Option<Op>,
    gpu: Vec<Op>,
    /// The upload memory's mapping, from the start of its buffer (the
    /// footprints' offsets are from there): null with no upload.
    base: *const u8,
    /// The pieces detiled, (level, slice).
    done: Vec<(u32, u32)>,
    /// A level the change brings lies partly in the buffer, or none whole.
    misplaced: bool,
    /// Level 0's slices as plain images, for [`cpu_image`].
    cpu: Vec<(u32, Vec<u8>)>,
    /// Asked for ([`kept_check`]): a hash of each piece detiled, (level,
    /// slice).
    hashes: Vec<((u32, u32), u64)>,
}

/// A hash of a piece detiled into upload memory at `data` (its footprint's
/// offset from there): the bytes of its rows, not the rows' padding.
///
/// # Safety
/// `data` holds the footprint.
unsafe fn piece_hash(data: *const u8, f: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT, rows: u32, row_bytes: u64) -> u64 {
    let mut h = blake3::Hasher::new();
    let (rows, pitch) = (rows as usize, f.Footprint.RowPitch as usize);
    for row in 0..f.Footprint.Depth as usize * rows {
        // SAFETY: the caller's.
        h.update(unsafe { std::slice::from_raw_parts(data.add(f.Offset as usize + row * pitch), row_bytes as usize) });
    }
    let bytes = h.finalize();
    u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("eight bytes"))
}

/// The console layout of the description `key` shifted to start at level
/// `first`, as the title shifts it (`desc_rewrite_texture_srv_mip_range`
/// 0x144ECC6C6: the width and the height shifted right by `first`, `first`
/// levels fewer).
fn shifted_layout(key: &[u32; 14], first: u32) -> Option<larp_formats::texture::Layout> {
    let mut k = *key;
    let width = ((u64::from(k[5]) << 32) | u64::from(k[4])) >> (first & 0x3F);
    k[4] = width as u32;
    k[5] = (width >> 32) as u32;
    k[6] >>= first & 0x1F;
    let levels = ((k[7] >> 16) as u16).wrapping_sub(first as u16);
    k[7] = (k[7] & 0xFFFF) | (u32::from(levels) << 16);
    crate::resource::placed_layout(&k)
}

/// Where the layout puts level `level` of slice `slice` in the range's
/// image: `[start, end)`.
fn place(layout: &larp_formats::texture::Layout, level: u32, slice: u32) -> (u64, u64) {
    let m = &layout.mips[level as usize];
    let start = u64::from(slice) * layout.slice_size + m.offset;
    let extent = match m.tail {
        Some(_) => layout.alignment,
        None => u64::from(m.pitch) * u64::from(m.rows) * u64::from(layout.desc.element_bytes),
    };
    (start, start + extent)
}

/// The subresource of `hosted` (of `shape`) that holds title level `level`
/// of slice `slice`, if it holds it.
fn subresource(shape: &Shape, hosted: &Hosted, level: u32, slice: u32) -> Option<u32> {
    let (base, held) = shape.levels();
    if level < held.max(base) {
        return None;
    }
    let d = hosted.desc();
    let mips = u32::from(d.MipLevels).max(1);
    let slices = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(d.DepthOrArraySize).max(1) };
    (level - base < mips && slice < slices).then_some(slice * mips + level - base)
}

/// The footprint of subresource `sub` of a texture of description `d`, its
/// rows, the bytes of a row with no padding, and its bytes.
fn footprint(d: &D3D12_RESOURCE_DESC, sub: u32) -> Option<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, u64)> {
    let host = crate::host::host()?;
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let (mut rows, mut row_bytes, mut bytes) = (0u32, 0u64, 0u64);
    // SAFETY: outputs for one subresource.
    unsafe {
        host.device.GetCopyableFootprints(
            d,
            sub,
            1,
            0,
            Some(&mut footprint),
            Some(&mut rows),
            Some(&mut row_bytes),
            Some(&mut bytes),
        );
    }
    (bytes != u64::MAX && bytes > 0).then_some((footprint, rows, row_bytes, bytes))
}

/// `layout` with the levels `pieces` names of slice `slice` placed where they
/// lie in a buffer that holds the range's image from `offset`, `len` bytes:
/// one slice of the buffer's size, those levels at their offsets in it (the
/// others at 0, never detiled from it). Its detiling of a level reads the
/// level's bytes where the full layout's would read them in the image.
fn relocated(
    layout: &larp_formats::texture::Layout,
    slice: u32,
    offset: u64,
    len: u64,
    pieces: &[(u32, u32)],
    shift: u32,
) -> larp_formats::texture::Layout {
    let mut r = layout.clone();
    r.slices = 1;
    r.slice_size = len;
    r.size = len;
    for (level, m) in r.mips.iter_mut().enumerate() {
        m.offset = if pieces.contains(&(level as u32 + shift, slice)) { place(layout, level as u32, slice).0 - offset } else { 0 };
    }
    r
}

/// Detiles the levels of `new` whose bytes lie whole in a buffer holding the
/// range's image from `offset` (`bytes`) into upload memory, as uploads into
/// `hosted`, of `shape`. A buffer that holds the whole image is detiled by
/// the layout as it is, whatever its kind (a volume's one level set, read
/// whole). A buffer that holds a part of it is cut by the levels' places,
/// for which the layout's slices must be the title's: one after the other,
/// every level of a slice in it (not 3D, thick or several samples).
///
/// `image`: the layout the range's bytes are in and the title level its
/// level 0 is, where that is not the texture's own ([`Range::shifted`]).
/// The bytes detiled are counted in `count`. With `hashes`, each piece
/// detiled is hashed ([`Detiled::hashes`]).
#[allow(clippy::too_many_arguments)]
fn detile(
    shape: &Shape,
    hosted: &Arc<Hosted>,
    new: (u32, u32),
    offset: u64,
    bytes: &[u8],
    cpu: bool,
    image: Option<&(larp_formats::texture::Layout, u32)>,
    count: usize,
    hashes: bool,
    gpu: bool,
) -> Detiled {
    let _zone = larp_tracy::zone!("mips: detile a read");
    let mut d = Detiled {
        upload: None,
        gpu: Vec::new(),
        base: std::ptr::null(),
        done: Vec::new(),
        misplaced: false,
        cpu: Vec::new(),
        hashes: Vec::new(),
    };
    let (layout, shift) = match image {
        Some((layout, shift)) => (layout, *shift),
        None => (shape.layout(), 0),
    };
    let three_d = layout.desc.dimension == larp_formats::texture::Dimension::Tex3d;
    let len = bytes.len() as u64;
    let end = offset + len;
    let whole = offset == 0 && len >= layout.size;
    if !whole && (layout.thick || three_d || layout.desc.samples != 1) {
        d.misplaced = true;
        return d;
    }
    let slices = if three_d { 1 } else { layout.slices };
    let mut pieces = Vec::new();
    for level in new.0.max(shift)..new.1.min(layout.desc.mips + shift) {
        for slice in 0..slices {
            if whole {
                pieces.push((level, slice));
                continue;
            }
            let (a, b) = place(layout, level - shift, slice);
            if a >= offset && b <= end {
                pieces.push((level, slice));
            } else if a < end && b > offset {
                d.misplaced = true;
            }
        }
    }
    if pieces.is_empty() {
        d.misplaced = true;
        return d;
    }
    // Each piece's footprint in the upload memory, from its start.
    let mut parts = Vec::with_capacity(pieces.len());
    let mut total = 0u64;
    for &(level, slice) in &pieces {
        let Some(sub) = subresource(shape, hosted, level, slice) else {
            d.misplaced = true;
            continue;
        };
        let Some((mut f, rows, row_bytes, n)) = footprint(hosted.desc(), sub) else {
            d.misplaced = true;
            continue;
        };
        total = total.next_multiple_of(PLACEMENT);
        f.Offset = total;
        total += n;
        parts.push((level, slice, sub, f, rows, row_bytes, n));
    }
    if parts.is_empty() {
        return d;
    }
    // Loaded textures retain CPU pointers into their upload buffer. Streamed
    // changes need those pointers only for CPU reads or kept-texture hashes.
    // Every other eligible piece is detiled by compute instead; a piece whose
    // GPU preparation declines (kill-switch, no pass, no scratch) stays here
    // and is detiled by the CPU as before.
    let mut cpu_parts = Vec::new();
    for (level, slice, sub, f, rows, row_bytes, n) in parts {
        let source = (|| {
            if !gpu || cpu || hashes { return None; }
            let m = &layout.mips[(level - shift) as usize];
            if rows != m.height || row_bytes != u64::from(m.width) * u64::from(layout.desc.element_bytes)
                || f.Footprint.Depth != 1
            {
                return None;
            }
            let (start, end) = place(layout, level - shift, slice);
            let start = usize::try_from(start.checked_sub(offset)?).ok()?;
            let end = usize::try_from(end.checked_sub(offset)?).ok()?;
            let source = bytes.get(start..end)?;
            crate::detile_gpu::prepare(layout, level - shift, source, f, n)
        })();
        if let Some(prepared) = source {
            d.done.push((level, slice));
            add(count, u64::from(f.Footprint.RowPitch) * u64::from(rows) * u64::from(f.Footprint.Depth));
            d.gpu.push(Op::GpuUpload { into: hosted.clone(), subresource: sub, prepared });
        } else {
            cpu_parts.push((level, slice, sub, f, rows, row_bytes, n));
        }
    }
    if cpu_parts.is_empty() {
        return d;
    }
    total = 0;
    for p in &mut cpu_parts {
        total = total.next_multiple_of(PLACEMENT);
        p.3.Offset = total;
        total += p.6;
    }
    let Some((buffer, at, data)) = crate::texevents::upload_memory(total) else {
        add(NO_UPLOAD, 1);
        return d;
    };
    let mut copies = Vec::with_capacity(cpu_parts.len());
    let slices: BTreeSet<u32> = cpu_parts.iter().map(|p| p.1).collect();
    for slice in slices {
        // (The title's slice in the layout as it is; the one slice of a
        // relocated one.)
        let (r, in_layout) = if whole { (layout.clone(), slice) } else { (relocated(layout, slice, offset, len, &pieces, shift), 0) };
        let these: Vec<&(u32, u32, u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, u64)> =
            cpu_parts.iter().filter(|p| p.1 == slice).collect();
        let detile_parts: Vec<crate::texture::Part> = these
            .iter()
            .map(|&&(mip, _, _, footprint, rows, _, _)| crate::texture::Part { mip: mip - shift, slice: in_layout, footprint, rows })
            .collect();
        if !crate::texture::detile_into(&r, bytes, data, &detile_parts) {
            add(NOT_DETILED, 1);
            continue;
        }
        for &&(level, slice, sub, f, rows, row_bytes, _) in &these {
            d.done.push((level, slice));
            if hashes {
                // SAFETY: the upload memory holds the footprint, written by
                // the detiling just now.
                d.hashes.push(((level, slice), unsafe { piece_hash(data, &f, rows, row_bytes) }));
            }
            add(count, u64::from(f.Footprint.RowPitch) * u64::from(rows) * u64::from(f.Footprint.Depth));
            let mut f = f;
            f.Offset += at;
            copies.push((sub, f));
        }
        // The title's CPU reads level 0: a plain image of it, tight rows.
        if cpu && these.iter().any(|p| p.0 == 0) {
            let m = &layout.mips[0];
            let row_bytes = m.width as usize * layout.desc.element_bytes as usize;
            let mut image = vec![0u8; row_bytes * m.height as usize];
            let slice_bytes = image.len();
            if r.detile(bytes, 0, in_layout, &mut image, row_bytes, slice_bytes).is_ok() {
                d.cpu.push((slice, image));
            }
        }
    }
    if !copies.is_empty() {
        d.upload = Some(Op::Upload { into: hosted.clone(), buffer, copies });
        d.base = data.wrapping_sub(at as usize).cast_const();
    }
    d
}

/// The plain image of level 0 of `r` (of `shape`'s layout), once each of its
/// slices was detiled.
fn cpu_image_of(r: &mut Record, shape: &Shape) -> Option<CpuImage> {
    let layout = shape.layout();
    if (r.cpu_slices.len() as u32) < layout.slices {
        return None;
    }
    let m = layout.mips.first()?;
    let slices = std::mem::take(&mut r.cpu_slices);
    let bytes: Vec<u8> = slices.into_values().flatten().collect();
    Some(CpuImage {
        bytes: bytes.into(),
        width: layout.desc.width,
        height: layout.desc.height,
        depth: layout.slices,
        row_bytes: m.width * layout.desc.element_bytes,
        rows: m.height,
    })
}

/// Completes `r`'s changes that are complete, oldest first: each only once
/// the one before it is.
fn advance(store: &mut Store, handle: u64, r: &mut Record) {
    while r.changes.front().is_some_and(|c| c.issued && c.open == 0) {
        let Some(c) = r.changes.pop_front() else { break };
        complete(store, handle, r, c);
    }
}

/// The change `c` of `handle` is complete: the levels it keeps are copied on
/// the card from the texture the handle shows into its own, which the
/// handle shows from now on, and the drain makes the slots showing the
/// handle again after those copies. Its texture enters the store if it
/// holds every piece of its levels; the texture shown before is let go
/// ([`Store::release`]). A change found in the store shows its texture with
/// no copy (module comment, "Kept textures": the order).
fn complete(store: &mut Store, handle: u64, r: &mut Record, c: Change) {
    let (Some(shape), Some(hosted)) = (c.shape, c.hosted) else { return };
    if c.found {
        let Some(name) = c.name else { return };
        // The texture it shows already: the change's hold is let go.
        if r.shown.as_ref().is_some_and(|(_, _, h)| Arc::ptr_eq(h, &hosted)) {
            store.release(name, &hosted);
            return;
        }
        exchange(handle, r, c.first, shape.clone(), hosted.clone(), Vec::new());
        if let (Some(old_name), Some((_, _, old))) = (r.shown_name, &r.shown) {
            store.release(old_name, old);
        }
        r.shown = Some((c.first, shape, hosted));
        (r.shown_name, r.shown_whole, r.shown_hashes) = (Some(name), true, c.found_hashes);
        return;
    }
    let layout = shape.layout();
    let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
    let missing = missing_pieces(&c.done, (c.new.0, c.new.1.min(layout.desc.mips)), slices);
    if missing > 0 {
        premise(PLACE, || {
            format!(
                "handle {handle:#x}: {missing} of the (level, slice) pieces of levels {}..{} it brings were in no read \
                 whole: not uploaded",
                c.new.0, c.new.1
            )
        });
    }
    // The levels it holds already, with nothing brought: no change.
    if c.new.0 == c.new.1 && r.shown.as_ref().is_some_and(|(first, ..)| *first == c.first) {
        return;
    }
    // Whether it will hold every piece of its levels, and their hashes.
    let mut whole = missing == 0;
    let mut hashes = c.hashes;
    let mut ops = Vec::new();
    let kept: Vec<u32> = (c.first..layout.desc.mips).filter(|l| !(c.new.0..c.new.1).contains(l)).collect();
    if !kept.is_empty() {
        match &r.shown {
            Some((_, old_shape, old)) => {
                whole &= r.shown_whole;
                let mut subresources = Vec::new();
                let mut lacking = 0;
                let mut bytes = 0;
                for &level in &kept {
                    for slice in 0..slices {
                        match (subresource(old_shape, old, level, slice), subresource(&shape, &hosted, level, slice)) {
                            (Some(from), Some(to)) => {
                                subresources.push((from, to));
                                bytes += footprint(hosted.desc(), to).map_or(0, |f| f.3);
                                if let Some(&h) = r.shown_hashes.as_ref().and_then(|h| h.get(&(level, slice))) {
                                    hashes.insert((level, slice), h);
                                }
                            }
                            _ => lacking += 1,
                        }
                    }
                }
                if lacking > 0 {
                    whole = false;
                    premise(PLACE, || format!("handle {handle:#x}: {lacking} pieces of the levels it keeps are not in its texture"));
                }
                add(CARD_COPIES, subresources.len() as u64);
                add(CARD_BYTES, bytes);
                if !subresources.is_empty() {
                    ops.push(Op::Copy { from: old.clone(), into: hosted.clone(), subresources });
                }
            }
            None => {
                whole = false;
                premise(PLACE, || {
                    format!("handle {handle:#x} keeps levels {kept:?} it never held (its first change brought none): not uploaded")
                });
            }
        }
    }
    exchange(handle, r, c.first, shape.clone(), hosted.clone(), ops);
    let hashes = kept_check().then(|| Arc::new(hashes));
    let indexed = match c.name {
        Some(name) if whole => store.enter(name, r.key, &hosted, hashes.clone()).then_some(name),
        _ => None,
    };
    if let (Some(old_name), Some((_, _, old))) = (r.shown_name, &r.shown) {
        store.release(old_name, old);
    }
    r.shown = Some((c.first, shape, hosted));
    (r.shown_name, r.shown_whole, r.shown_hashes) = (indexed, whole, hashes);
}

/// `hosted` (of `shape`, from title level `first`) is `handle`'s texture
/// from now on, after `ops`: the registry's entry and the ops under the
/// queue's lock, so a drain takes both or neither (its making of the
/// handle's slots finds the new entry). A texture no drain has sent waits
/// behind the handle's entry until the drain that takes these ops has
/// sent them (`crate::texevents::handle_shows`, `handles_sent`): that drain
/// finds it waiting, as the registry has it before the ops are queued.
fn exchange(handle: u64, r: &Record, first: u32, shape: Arc<Shape>, hosted: Arc<Hosted>, mut ops: Vec<Op>) {
    ops.push(Op::Shows { handle, hosted: hosted.clone() });
    add(EXCHANGED, 1);
    let mut queued = OPS.lock().unwrap_or_else(|e| e.into_inner());
    crate::texevents::handle_shows(handle, r.key, first, shape, hosted);
    queued.extend(ops);
}

/// A plain image of a texture's level ([`cpu_image`]: level 0;
/// [`level_image`]: the level asked for): tight rows (of blocks for a
/// block-compressed format), slices in order.
#[derive(Clone, Debug)]
pub struct CpuImage {
    pub bytes: std::sync::Arc<[u8]>,
    /// The level's width and height in texels, and its depth (a volume's)
    /// or slices.
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// The bytes of one row (of blocks) in `bytes`, and the rows of a slice.
    pub row_bytes: u32,
    pub rows: u32,
}

/// The plain image of level 0 kept for a handle handed out with
/// [`Range::cpu_read`]; none while level 0 has not been detiled for it.
pub fn cpu_image(handle: u64) -> Option<CpuImage> {
    with_mips(|m| match mip_record(m, handle) {
        Ok(r) => r.cpu_image.clone(),
        Err(kind) => {
            premise(kind, || format!("cpu_image({handle:#x})"));
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Kept textures (module comment).

/// Frames after a drop when its bytes are taken to be free space of the
/// heaps by the allocator's own count: the slots that showed the texture keep it for up to
/// `crate::texevents`' two frames of linger, and its memory goes when the
/// submissions running at the drop have finished (`crate::host::retire`).
const GOING_FRAMES: u64 = 3;

/// The operations the mip store needs from a hosted texture. Monomorphized
/// for the production `Arc<Hosted>` and deterministic store tests.
trait StoreTexture: Clone {
    fn same(&self, other: &Self) -> bool;
    fn unmade(&self) -> bool;
    fn bytes(&self) -> Option<u64>;
    /// Its entry left the registry (or was replaced): a slot may keep it for
    /// a frame or two, so its bytes are not free space yet. Retirement reads
    /// it (`crate::mips`, the kept textures).
    #[allow(dead_code)]
    fn leaving(&self) -> bool;
}

impl StoreTexture for Arc<Hosted> {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(self, other)
    }

    fn unmade(&self) -> bool {
        self.as_ref().unmade()
    }

    fn bytes(&self) -> Option<u64> {
        self.as_ref().bytes()
    }

    fn leaving(&self) -> bool {
        self.as_ref().leaving()
    }
}

/// A texture of the store.
struct Stored<T = Arc<Hosted>> {
    hosted: T,
    /// The description it is of: a name found with another is not taken.
    key: [u32; 14],
    /// The handles that show it and the open changes that took it; none:
    /// kept, at `since` in [`Store::kept`], of `bytes`.
    users: u32,
    since: u64,
    bytes: u64,
    /// With [`kept_check`]: its pieces' hashes.
    hashes: Option<Arc<Hashes>>,
}

/// First mip levels present in [`Store`], indexed by source `(path, index)`.
/// Lookups scan only the few mip variants retained for that source texture.
#[derive(Default)]
struct ContentIndex(HashMap<(u32, u32), Vec<u32>>);

impl ContentIndex {
    fn insert(&mut self, name: Name) {
        let levels = self.0.entry((name.path, name.index)).or_default();
        if !levels.contains(&name.first) {
            levels.push(name.first);
        }
    }

    fn remove(&mut self, name: Name) {
        if let Some(levels) = self.0.get_mut(&(name.path, name.index)) {
            levels.retain(|&f| f != name.first);
            if levels.is_empty() {
                self.0.remove(&(name.path, name.index));
            }
        }
    }

    /// The first levels of `name`'s source in the index finer than its own.
    fn finer(&self, name: Name) -> impl Iterator<Item = u32> + '_ {
        self.0
            .get(&(name.path, name.index))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&f| f < name.first)
    }

    #[cfg(test)]
    fn has_finer(&self, name: Name) -> bool {
        self.finer(name).next().is_some()
    }
}

/// Every complete mip texture on the card by its name (module comment,
/// "Kept textures"). Under the handles' lock.
struct Store<T = Arc<Hosted>> {
    by_name: HashMap<Name, Stored<T>>,
    by_content: ContentIndex,
    /// The kept side, least recently kept first: by when, the name.
    kept: BTreeMap<u64, Name>,
    tick: u64,
    kept_bytes: u64,
    /// Bytes dropped that the system may count still: submissions started
    /// and the frame at the drop, the bytes.
    going: VecDeque<(u64, u64, u64)>,
    /// The frame of the last look at the card's memory ([`Store::trim`]).
    looked: Option<u64>,
    /// The kept-side ceiling at that look (zero without a budget).
    limit: u64,
    /// For the stall experiment (`crate::stabviz`): the names dropped in the
    /// last frames, to tell a kept texture asked for again from one never
    /// seen. None until asked for.
    recent: Option<crate::stabviz::RecentDrops>,
}

impl<T> Default for Store<T> {
    fn default() -> Self {
        Self {
            by_name: HashMap::new(),
            by_content: ContentIndex::default(),
            kept: BTreeMap::new(),
            tick: 0,
            kept_bytes: 0,
            going: VecDeque::new(),
            looked: None,
            limit: 0,
            recent: None,
        }
    }
}

/// Frames a dropped texture's name is remembered, for the stall
/// experiment's churn count (`crate::stabviz`): a texture asked for again
/// within them was dropped under the budget and uploaded again.
const CHURN_FRAMES: u64 = 120;

/// A name as one number for [`Store::recent`] (FNV-1a of its fields).
fn name_key(name: &Name) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in [name.path, name.index, name.first] {
        h ^= u64::from(v);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl<T: StoreTexture> Store<T> {
    fn insert_entry(&mut self, name: Name, stored: Stored<T>) {
        // A replaced texture is dropped here (no `deferred`: the MIPS lock is
        // released before anything is destroyed, `crate::host::retire`).
        self.by_name.insert(name, stored);
        self.by_content.insert(name);
    }

    fn remove_entry(&mut self, name: Name) -> Option<Stored<T>> {
        let removed = self.by_name.remove(&name)?;
        self.by_content.remove(name);
        Some(removed)
    }

    /// The texture of `name` for a change of a handle of description `key`
    /// (texinfo `texinfo`, for the premise), now one of its users, with its
    /// hashes; none: not on the card (counted).
    fn find(&mut self, name: Name, key: &[u32; 14], texinfo: usize) -> Option<(T, Option<Arc<Hashes>>)> {
        if crate::stabviz::on() && !self.by_name.contains_key(&name) {
            let frame = crate::frame::current();
            let recent = self.recent.get_or_insert_with(|| crate::stabviz::RecentDrops::new(1024, CHURN_FRAMES));
            if recent.hit(frame, name_key(&name)) {
                crate::stabviz::mip_churn();
            }
        }
        let Some(s) = self.by_name.get_mut(&name) else {
            add(NOT_FOUND, 1);
            return None;
        };
        if s.key != *key {
            let other = s.key;
            premise(KEPT_OTHER_DESC, || {
                format!("{name:?} (texinfo {texinfo:#x}) asked for with description {key:x?}; the store's is of {other:x?}")
            });
            add(NOT_FOUND, 1);
            return None;
        }
        if s.hosted.unmade() {
            add(NOT_FOUND, 1);
            return None;
        }
        if s.users == 0 {
            self.kept.remove(&s.since);
            self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
            add(FROM_KEPT, 1);
        } else {
            add(FROM_SHOWN, 1);
        }
        s.users += 1;
        Some((s.hosted.clone(), s.hashes.clone()))
    }

    /// A finer set of `name`'s source in the store that a handle of
    /// description `key` could be given ([`Store::find`]): made, and of that
    /// description. Only such a set lets a coarser one go.
    fn has_usable_finer(&self, name: Name, key: &[u32; 14]) -> bool {
        self.by_content.finer(name).any(|first| {
            self.by_name
                .get(&Name { first, ..name })
                .is_some_and(|s| s.key == *key && !s.hosted.unmade())
        })
    }

    /// Whether the kept side is at its ceiling with `adding` more bytes. Only
    /// then does a coarser kept set make way for a finer one of its source:
    /// with room to spare it stays, for a re-stream that starts coarse.
    ///
    /// This is the low-risk variant of the port plan (3a): exactly the
    /// ceiling [`Store::trim_to_limit`] enforces, since this lineage has no
    /// cached card-pressure deficit (`pressure_need`) to add. The cost is
    /// eagerness under card pressure only: a coarser set is retired when the
    /// kept side is at its ceiling, not merely when the card is short.
    fn short_of_room(&self, adding: u64) -> bool {
        self.limit == 0 || self.kept_bytes.saturating_add(adding) > self.limit
    }

    /// `hosted`, a complete texture of `name` that a handle shows from now
    /// on, made by a change that was not found: the store's, with that
    /// handle its user, unless a texture of the name has users already (it
    /// was read again while another was on its way: shown, not indexed). A
    /// kept one of the name is dropped for it.
    fn enter(&mut self, name: Name, key: [u32; 14], hosted: &T, hashes: Option<Arc<Hashes>>) -> bool {
        self.enter_at(name, key, hosted, hashes, crate::frame::current())
    }

    fn enter_at(
        &mut self,
        name: Name,
        key: [u32; 14],
        hosted: &T,
        hashes: Option<Arc<Hashes>>,
        frame: u64,
    ) -> bool {
        if let Some(s) = self.by_name.get(&name) {
            if s.users > 0 {
                add(NOT_INDEXED, 1);
                return false;
            }
            self.kept.remove(&s.since);
            self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
            add(SUPERSEDED, 1);
        }
        self.insert_entry(name, Stored { hosted: hosted.clone(), key, users: 1, since: 0, bytes: 0, hashes });
        self.drop_coarser_kept(name, frame);
        true
    }

    /// Drops older coarser kept entries (`entry.first > name.first`) for the
    /// same `(path, index)` when a finer level set is inserted or kept, if
    /// the finer one is made, the coarser ones are of its description, and
    /// the store is short of room ([`Store::short_of_room`]).
    /// Retaining the index in place avoids allocating a temporary name list.
    fn drop_coarser_kept(&mut self, name: Name, frame: u64) {
        let Some(finer_key) = self.by_name.get(&name).filter(|s| !s.hosted.unmade()).map(|s| s.key) else {
            return;
        };
        if !self.short_of_room(0) {
            return;
        }
        let key = (name.path, name.index);
        let mut empty = false;
        if let Some(levels) = self.by_content.0.get_mut(&key) {
            levels.retain(|&first| {
                if first <= name.first {
                    return true;
                }
                let candidate = Name { path: name.path, index: name.index, first };
                let stored = self.by_name.get(&candidate);
                // Every change to `by_name` goes through `insert_entry` and
                // `remove_entry`; release builds still drop a stale level.
                debug_assert!(stored.is_some(), "{candidate:?} is in the content index but not in the store");
                let Some(stored) = stored else { return false };
                if stored.users > 0 || stored.key != finer_key {
                    return true;
                }
                if let Some(removed) = self.by_name.remove(&candidate) {
                    self.kept.remove(&removed.since);
                    self.kept_bytes = self.kept_bytes.saturating_sub(removed.bytes);
                    if !removed.hosted.leaving() {
                        self.going.push_back((crate::host::started(), frame, removed.bytes));
                    }
                    // No `deferred` here: the texture drops under the MIPS
                    // lock as `drop_named`'s does (the lock is released before
                    // anything is destroyed, `crate::host::retire`).
                    add(COARSER_RETIRED, 1);
                }
                false
            });
            empty = levels.is_empty();
        }
        if empty {
            self.by_content.0.remove(&key);
        }
    }

    /// One user of `name`'s texture `hosted` lets it go (a handle released,
    /// another texture shown in its place, a found change discarded). With
    /// none left it is kept, if the host made it (and, when the store is
    /// short of room, no usable finer mip set of the same texture is in it);
    /// else it leaves the store.
    fn release(&mut self, name: Name, hosted: &T) {
        self.release_at(name, hosted, crate::frame::current(), |store| store.trim());
    }

    fn release_at(&mut self, name: Name, hosted: &T, frame: u64, trim: impl FnOnce(&mut Self)) {
        let (bytes, key) = {
            let Some(s) = self.by_name.get_mut(&name).filter(|s| s.hosted.same(hosted)) else { return };
            s.users = s.users.saturating_sub(1);
            if s.users > 0 {
                return;
            }
            (s.hosted.bytes(), s.key)
        };
        let Some(bytes) = bytes else {
            self.remove_entry(name);
            return;
        };
        if self.short_of_room(bytes) && self.has_usable_finer(name, &key) {
            if let Some(removed) = self.remove_entry(name) {
                if !removed.hosted.leaving() {
                    self.going.push_back((crate::host::started(), frame, bytes));
                }
                add(COARSER_RETIRED, 1);
            }
            return;
        }
        self.tick += 1;
        if let Some(s) = self.by_name.get_mut(&name) {
            (s.since, s.bytes) = (self.tick, bytes);
        }
        self.kept.insert(self.tick, name);
        self.kept_bytes += bytes;
        add(KEPT_ENTERED, 1);
        self.drop_coarser_kept(name, frame);
        trim(self);
    }

    /// Drops kept textures, least recently kept first, until the host
    /// textures' heaps have the free space the card's budget asks for
    /// (module comment, "The limit"; the bytes dropped whose textures may
    /// not have gone yet count as free). With no budget reported, nothing
    /// is kept. The card is queried once a frame. The ceiling is enforced
    /// at every keep because a frame can release tens of textures.
    fn trim(&mut self) {
        self.trim_with(
            crate::frame::current(),
            crate::cardmem::figures,
            crate::host::finished,
            crate::texheap::bytes,
        );
    }

    /// [`Store::trim`] with the frame, the card's figures, the last finished
    /// submission and the heaps' bytes given (the tests supply them). The
    /// ceiling is cached even with nothing kept, so a later release need not
    /// query the card on a worker (as upstream does).
    fn trim_with(
        &mut self,
        frame: u64,
        figures: impl FnOnce() -> Option<crate::cardmem::Figures>,
        finished: impl FnOnce() -> u64,
        heap_bytes: impl FnOnce() -> Option<[u64; 2]>,
    ) {
        let had_kept = !self.kept.is_empty();
        if self.looked == Some(frame) {
            self.trim_to_limit(frame);
            return;
        }
        self.looked = Some(frame);
        let finished = finished();
        self.going.retain(|&(started, at, _)| finished < started || frame < at + GOING_FRAMES);
        let Some(f) = figures() else {
            if had_kept {
                premise(KEPT_NO_BUDGET, || "the system reports no budget for the card's memory: nothing is kept".into());
            }
            self.limit = 0;
            self.trim_to_limit(frame);
            return;
        };
        self.limit = kept_limit(f.target(), kept_cap());
        self.trim_to_limit(frame);
        if self.kept.is_empty() {
            return;
        }
        let going: u64 = self.going.iter().map(|g| g.2).sum();
        let asked = f.used.saturating_add(f.reserve()).saturating_sub(f.target());
        if asked == 0 {
            return;
        }
        let Some([heaps, taken]) = heap_bytes() else { return };
        let mut free = heaps.saturating_sub(taken) + going;
        while free < asked {
            let Some(bytes) = self.drop_oldest(frame) else { break };
            free += bytes;
        }
    }

    fn trim_to_limit(&mut self, frame: u64) {
        while self.limit == 0 || self.kept_bytes > self.limit {
            if self.drop_oldest(frame).is_none() {
                break;
            }
        }
    }

    /// The least recently kept texture leaves the store (counted): its
    /// bytes, none with nothing kept.
    /// The kept textures `which` picks leave the store (counted, as
    /// [`Store::drop_oldest`]'s): how many.
    /// (LarpCity PR #5691: heap compaction.)
    fn drop_where(&mut self, frame: u64, which: impl Fn(&Stored<T>) -> bool) -> u64 {
        let picked: Vec<u64> = self
            .kept
            .iter()
            .filter(|(_, name)| self.by_name.get(name).is_some_and(&which))
            .map(|(&since, _)| since)
            .collect();
        let mut dropped = 0;
        for since in picked {
            if let Some(name) = self.kept.remove(&since) {
                self.drop_named(frame, name);
                dropped += 1;
            }
        }
        dropped
    }

    fn drop_oldest(&mut self, frame: u64) -> Option<u64> {
        let (_, name) = self.kept.pop_first()?;
        self.drop_named(frame, name)
    }

    /// Kept texture `name`, out of [`Store::kept`] already, leaves the store
    /// (counted): its bytes.
    /// (LarpCity PR #5691: heap compaction.)
    fn drop_named(&mut self, frame: u64, name: Name) -> Option<u64> {
        if crate::stabviz::on() {
            let key = name_key(&name);
            self.recent.get_or_insert_with(|| crate::stabviz::RecentDrops::new(1024, CHURN_FRAMES)).note(frame, key);
        }
        let s = self.remove_entry(name)?;
        self.kept_bytes = self.kept_bytes.saturating_sub(s.bytes);
        // A texture whose registry entry already left is not free space the
        // system counts yet, and its bytes were credited when it left: as in
        // `drop_coarser_kept` and `release_at`, only a not-leaving drop adds
        // to `going`.
        if !s.hosted.leaving() {
            self.going.push_back((crate::host::started(), frame, s.bytes));
        }
        add(DROPPED, 1);
        add(DROPPED_BYTES, s.bytes);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED, 1);
        crate::cardmem::add(crate::cardmem::KEPT_DROPPED_BYTES, s.bytes);
        Some(s.bytes)
    }
}

/// An explicit launch limit takes precedence over the target-based ceiling.
fn kept_limit(target: u64, cap: Option<u64>) -> u64 {
    cap.unwrap_or_else(|| (target / 24).clamp(128 << 20, 512 << 20))
}

/// `LARP_KEPT_MIPS_MB=<n>`: an optional override of [`kept_limit`], in MiB.
fn kept_cap() -> Option<u64> {
    static CAP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("LARP_KEPT_MIPS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .and_then(|mb| mb.checked_shl(20))
    })
}

/// The bytes of the kept textures (`crate::hostmem`'s line), under the
/// handles' lock.
pub(crate) fn kept_bytes() -> u64 {
    with_mips(|m| m.store.kept_bytes)
}

/// The store's look at the card's memory once per frame (`Host::mips_send`,
/// larpcity #3035): avoids acquiring the global `MIPS` mutex on every split
/// submission within the same frame. Check the pools at most once a frame,
/// and only walk their heaps under memory pressure (LarpCity PR #5691).
///
/// NOTE: Do NOT call `ID3D12Device1::SetResidencyPriority` on `Hosted::made()`
/// resources — they are placed resources (`CreatePlacedResource` inside D3D12MA
/// heaps), and the D3D12 spec forbids `SetResidencyPriority` on placed resources
/// (triggers `DXGI_ERROR_INVALID_CALL` 0x887A0001 when VRAM crosses threshold).
pub(crate) fn submission() {
    static LAST_TRIM_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    if LAST_TRIM_FRAME.load(Relaxed) == frame || LAST_TRIM_FRAME.swap(frame, Relaxed) == frame {
        return;
    }
    with_mips(|m| m.store.trim());
    if compact_enabled() {
        check_compaction();
    }
}

// ---------------------------------------------------------------------------
// Compaction. (LarpCity PR #5691.)
//
// A heap of the host textures' pools goes back to the system only when it is
// empty (`crate::texheap`), and the title's streamed textures come and go a
// few megabytes at a time: after a while of streaming most heaps hold a few
// textures each, and the free space between them is the card's memory held
// for nothing. So while the pools' free space is past their slack
// (`crate::texheap::compaction_wanted`), the textures of the heaps that hold
// least (at most half their size, `crate::texheap::sparse`) are moved into
// the free space of fuller heaps, a few each frame: kept ones
// (`Store::kept`) are dropped, shown ones copied on the card into a texture
// placed there (`crate::texheap::relocate`, never a new heap) which the
// handles showing them show from then on, as a change's texture is (the
// copy and the exchange are one with a change's: [`exchange`],
// `Host::mips_send`). The texture left is retired as any texture a handle
// stops showing: the slots showing it keep it until their lists have
// finished. A heap whose textures are all gone is the allocator's to give
// back.
//
// What is moved: a handle's shown texture once its first drain's copy is
// behind every list (`Hosted::settled`), with no change of the handle open (a
// change copies from the texture shown at its completion), and every user of
// it a handle that shows it (the store's count): an open change of another
// handle that took it from the store would show it later. A loaded handle's
// texture is moved only while no resource object of the layer's holds it
// (`object_asked`: the object has the texture itself) and its upload has
// gone. Textures of several planes are left where they are.
//
// `LARP_COMPACT_TEXTURES=0` opts out of the compaction (read once), which
// is on by default, so it can be A/B benchmarked.

/// The most bytes and textures moved at one look.
const COMPACT_MOST_BYTES: u64 = 32 << 20;
const COMPACT_MOST_TEXTURES: usize = 48;
/// The most sparse heaps looked at, and what a heap holds at most to be one
/// (thousandths of its size).
const COMPACT_HEAPS: usize = 64;
const SPARSE_MILLI: u64 = 500;
/// Relocations refused in a look before it ends (no room in fuller heaps).
const COMPACT_MOST_REFUSED: u32 = 4;

/// Since the start: textures moved and their bytes, kept ones dropped from
/// sparse heaps, moves refused.
static COMPACTED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Whether the compaction runs ([`compact`]): on, unless
/// `LARP_COMPACT_TEXTURES=0`.
fn compact_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_COMPACT_TEXTURES").as_deref() != Ok("0"))
}

/// The subresources of a texture of `desc` with one plane; none for a format
/// of several planes (depth with stencil, video).
fn single_plane_subresources(desc: &D3D12_RESOURCE_DESC) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::Common::*;
    const PLANES: [DXGI_FORMAT; 13] = [
        DXGI_FORMAT_R32G8X24_TYPELESS,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
        DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_X32_TYPELESS_G8X24_UINT,
        DXGI_FORMAT_R24G8_TYPELESS,
        DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_X24_TYPELESS_G8_UINT,
        DXGI_FORMAT_NV12,
        DXGI_FORMAT_P010,
        DXGI_FORMAT_P016,
        DXGI_FORMAT_420_OPAQUE,
        DXGI_FORMAT_NV11,
    ];
    if PLANES.contains(&desc.Format) || desc.SampleDesc.Count != 1 {
        return None;
    }
    let slices = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    Some(u32::from(desc.MipLevels) * slices)
}

/// Heap statistics take allocator locks. Check pressure first and sample
/// fragmentation without holding up streaming workers on the handles lock.
/// The move itself always rechecks the live handles and the allocator.
fn check_compaction() {
    static COMPACT_ALWAYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let always = *COMPACT_ALWAYS.get_or_init(|| {
        std::env::var("LARP_COMPACT_TEXTURES")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("always"))
    });
    let figures = crate::cardmem::figures().map(|f| (f.used, f.target()));
    let Some(card_over) = compaction_pressure(figures, always) else { return };
    let Some([_, pooled, all, taken_all]) = crate::texheap::block_usage() else { return };
    let taken = taken_all.saturating_sub(all.saturating_sub(pooled));
    if !crate::texheap::compaction_wanted(pooled, taken, crate::texheap::block(), card_over) {
        return;
    }
    let Some((ids, free)) = crate::texheap::sparse(SPARSE_MILLI, COMPACT_HEAPS) else { return };
    if ids.is_empty() || free == 0 {
        return;
    }
    // The shim's page and pool revisions, where it reports them (it does not
    // for more heaps than it keeps): refusals then reopen on a change of the
    // pool, and the resume cursor is kept per allocator page. Without them,
    // page 0 and revision 0, and a refusal expires by frame.
    let stats = crate::texheap::sparse_stats(ids.len());
    let pressure = Pressure {
        over_target: card_over,
        at_budget: figures.is_some_and(|(used, target)| used >= target),
        level: crate::cardmem::pressure_level(),
    };
    let sparse = SparseHeaps::scanned(ids, stats, pressure);
    // Under pressure we can retry on the next frame if a worker is
    // publishing a change. Never stall a submission for optional upkeep.
    if let Ok(mut guard) = MIPS.try_lock()
        && let Some(m) = guard.as_mut()
    {
        compact(m, &sparse);
    }
}

fn compaction_pressure(figures: Option<(u64, u64)>, always: bool) -> Option<bool> {
    match figures {
        Some((used, target)) if always || used > target.saturating_sub(256 << 20) => Some(used > target),
        _ if always => Some(false),
        _ => None,
    }
}

/// The most bytes and textures moved at one look when the card is calm
/// (below its target): a smaller slice, so a look does not absorb a long
/// driver-and-descriptor burst. Under pressure the [`COMPACT_MOST_BYTES`]
/// slice (vodka `maintenance.rs:352-384`).
const COMPACT_CALM_BYTES: u64 = 8 << 20;
const COMPACT_CALM_TEXTURES: usize = 12;

/// How a look found the card, for the slice and the refusal history: over
/// the target, at it, and a level counting pressure changes. Vodka's
/// `Pressure` (`maintenance.rs:319`): a change reopens every refusal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pressure {
    over_target: bool,
    at_budget: bool,
    level: u32,
}

impl Pressure {
    fn under(self) -> bool {
        self.over_target || self.at_budget || self.level > 0
    }
}

/// The sparse heaps one look scans, with what the refusal history keys on:
/// the allocator page they came from, each heap's pool revision, and the
/// card's pressure. The page and revisions are the shim's
/// (`texheap::sparse_stats`); where it reports none, page 0 and revision 0
/// for every heap, and a refusal expires by frame.
struct SparseHeaps {
    ids: Vec<u64>,
    page: usize,
    revisions: Vec<u64>,
    pressure: Pressure,
}

impl SparseHeaps {
    /// One look's heaps with the shim's page and revisions, by rank; a
    /// revision the shim did not report is 0.
    fn scanned(ids: Vec<u64>, stats: Option<(usize, Vec<u64>)>, pressure: Pressure) -> Self {
        let (page, revisions) = match stats {
            Some((page, revisions)) => {
                (page, ids.iter().enumerate().map(|(rank, _)| revisions.get(rank).copied().unwrap_or(0)).collect())
            }
            None => (0, vec![0; ids.len()]),
        };
        Self { ids, page, revisions, pressure }
    }
}

/// Why a relocation was refused, and how many frames its heap waits before
/// it is tried again (vodka `maintenance.rs:301-315`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // `Rejected` and `Driver` await the shim's refusal code.
enum Refusal {
    NoFit,
    Rejected,
    Driver,
}

impl Refusal {
    fn retry_after(self) -> u64 {
        match self {
            Self::NoFit => 16,
            Self::Rejected => 8,
            Self::Driver => 0,
        }
    }
}

/// What one candidate's turn did: passed over (nothing to move), refused,
/// or placed with the bytes moved.
enum Attempt {
    Skip,
    Refused(Refusal),
    Placed(u64),
}

/// The work one look may do.
#[derive(Clone, Copy)]
struct Limits {
    max_textures: usize,
    max_bytes: u64,
}

impl Limits {
    #[cfg(test)]
    const fn full() -> Self {
        Self { max_textures: COMPACT_MOST_TEXTURES, max_bytes: COMPACT_MOST_BYTES }
    }

    fn for_pass(pressure: Pressure) -> Self {
        if pressure.under() {
            Self { max_textures: COMPACT_MOST_TEXTURES, max_bytes: COMPACT_MOST_BYTES }
        } else {
            Self { max_textures: COMPACT_CALM_TEXTURES, max_bytes: COMPACT_CALM_BYTES }
        }
    }
}

/// The placement loop: up to `limits`, ending after [`COMPACT_MOST_REFUSED`]
/// refusals. Returns the placed sources.
fn place_limited<T>(order: Vec<T>, limits: Limits, mut relocate: impl FnMut(&T) -> Attempt) -> Vec<T> {
    let mut placed = Vec::new();
    let (mut total, mut refused) = (0u64, 0u32);
    for source in order {
        if placed.len() >= limits.max_textures || total >= limits.max_bytes || refused >= COMPACT_MOST_REFUSED {
            break;
        }
        match relocate(&source) {
            Attempt::Skip => continue,
            Attempt::Refused(_) => refused += 1,
            Attempt::Placed(bytes) => {
                total = total.saturating_add(bytes);
                placed.push(source);
            }
        }
    }
    placed
}

/// What earlier looks refused, so a blocked prefix does not hide the tail:
/// per (heap, hosted) the pool revision and the frame to try it again, and
/// per allocator page where the last look stopped. Vodka's `Refusals`
/// (`maintenance.rs:317-330`). Holds no GPU resource.
#[derive(Default)]
struct Refusals {
    pressure: Pressure,
    seen: HashMap<(u64, usize), (u64, u64)>,
    resume_after: Vec<Option<(u64, usize)>>,
}

impl Refusals {
    fn place_limited<T>(
        &mut self,
        mut order: Vec<T>,
        sparse: &SparseHeaps,
        frame: u64,
        limits: Limits,
        identity: impl Fn(&T) -> (u64, usize),
        rank: impl Fn(&T) -> usize,
        mut relocate: impl FnMut(&T) -> Attempt,
    ) -> Vec<T> {
        if self.pressure != sparse.pressure {
            self.seen.clear();
            self.resume_after.clear();
            self.pressure = sparse.pressure;
        }
        self.seen.retain(|_, &mut (_, retry)| retry > frame);
        if self.resume_after.len() <= sparse.page {
            self.resume_after.resize(sparse.page + 1, None);
        }
        let cursor = &mut self.resume_after[sparse.page];
        if let Some(last) = cursor.take()
            && let Some(i) = order.iter().position(|candidate| identity(candidate) == last)
        {
            order.rotate_left(i + 1);
        }
        let mut failures = 0u32;
        place_limited(order, limits, |candidate| {
            let key = identity(candidate);
            let revision = sparse.revisions.get(rank(candidate)).copied().unwrap_or(0);
            if self.seen.get(&key).is_some_and(|&(seen, _)| seen == revision) {
                return Attempt::Skip;
            }
            match relocate(candidate) {
                Attempt::Refused(reason) => {
                    failures += 1;
                    if failures == COMPACT_MOST_REFUSED {
                        *cursor = Some(key);
                    }
                    let delay = reason.retry_after();
                    if delay != 0 {
                        self.seen.insert(key, (revision, frame.saturating_add(delay)));
                    }
                    Attempt::Refused(reason)
                }
                other => other,
            }
        })
    }
}

fn compact(m: &mut Mips, sparse: &SparseHeaps) {
    let Some(host) = crate::host::host() else { return };
    let rank = |heap: u64| sparse.ids.iter().position(|&h| h == heap);
    // Kept textures there go first: nothing shows them.
    let frame = crate::frame::current();
    let dropped = m.store.drop_where(frame, |s| rank(s.hosted.heap()).is_some());
    COMPACTED[2].fetch_add(dropped, Relaxed);
    // The shown textures there, by texture: the handles showing each.
    struct Group {
        rank: usize,
        hosted: Arc<Hosted>,
        name: Option<Name>,
        handles: Vec<u64>,
    }
    let mut groups: HashMap<*const Hosted, Group> = HashMap::new();
    let mut blocked: HashSet<*const Hosted> = HashSet::new();
    for (index, slot) in m.slots.iter().enumerate() {
        let Some(r) = slot.record.as_ref() else { continue };
        let Some((_, _, hosted)) = r.shown.as_ref() else { continue };
        let Some(at) = rank(hosted.heap()) else { continue };
        let key = Arc::as_ptr(hosted);
        let movable = r.changes.is_empty()
            && hosted.settled()
            && r.loaded.as_ref().is_none_or(|l| l.objects == 0 && l.unsent.is_none() && l.sent);
        if !movable {
            blocked.insert(key);
            continue;
        }
        let handle = handle_of(index as u32, slot.generation);
        groups
            .entry(key)
            .or_insert_with(|| Group { rank: at, hosted: hosted.clone(), name: r.shown_name, handles: Vec::new() })
            .handles
            .push(handle);
    }
    let mut order: Vec<Group> = groups
        .into_iter()
        .filter(|(key, g)| {
            !blocked.contains(key)
                && match g.name {
                    // Every user of it shows it: no open change took it.
                    Some(name) => m
                        .store
                        .by_name
                        .get(&name)
                        .is_some_and(|s| Arc::ptr_eq(&s.hosted, &g.hosted) && s.users as usize == g.handles.len()),
                    None => g.handles.len() == 1,
                }
        })
        .map(|(_, g)| g)
        .collect();
    order.sort_by_key(|g| g.rank);
    static HISTORY: OnceLock<Mutex<Refusals>> = OnceLock::new();
    let Ok(mut history) = HISTORY.get_or_init(Default::default).try_lock() else { return };
    let limits = Limits::for_pass(sparse.pressure);
    history.place_limited(
        order,
        sparse,
        frame,
        limits,
        |g| (g.hosted.heap(), Arc::as_ptr(&g.hosted) as usize),
        |g| g.rank,
        |g| {
            let Some(old) = g.hosted.made() else { return Attempt::Skip };
            let Some(count) = single_plane_subresources(g.hosted.desc()) else { return Attempt::Skip };
            let Some((texture, size)) = crate::texheap::relocate(host, old) else {
                COMPACTED[3].fetch_add(1, Relaxed);
                return Attempt::Refused(Refusal::NoFit);
            };
            let new = g.hosted.moved(texture, size);
            let mut ops = vec![Op::Copy {
                from: g.hosted.clone(),
                into: new.clone(),
                subresources: (0..count).map(|i| (i, i)).collect(),
            }];
            for &handle in &g.handles {
                let Ok(r) = record_in(&mut m.slots, handle) else { continue };
                let Some((first, shape, _)) = r.shown.clone() else { continue };
                exchange(handle, r, first, shape.clone(), new.clone(), std::mem::take(&mut ops));
                r.shown = Some((first, shape, new.clone()));
            }
            if let Some(s) = g.name.and_then(|name| m.store.by_name.get_mut(&name))
                && Arc::ptr_eq(&s.hosted, &g.hosted)
            {
                s.hosted = new;
            }
            COMPACTED[0].fetch_add(1, Relaxed);
            COMPACTED[1].fetch_add(size, Relaxed);
            Attempt::Placed(size)
        },
    );
}

/// The compaction since the start (the budget's line, `crate::cardmem`):
/// textures moved, their bytes, kept textures dropped from sparse heaps,
/// moves refused for room.
pub(crate) fn compacted() -> [u64; 4] {
    std::array::from_fn(|i| COMPACTED[i].load(Relaxed))
}

/// Diagnostics builds with `LARP_KEPT_CHECK=1` (read once): a change
/// answered from the store is still read and detiled as before, and the
/// hash of each piece it detiles is compared with the hash of what filled
/// the found texture there ([`Stored::hashes`], made at its fill and
/// carried through the card copies of the levels a change keeps). The
/// found texture is the one shown all the same.
fn kept_check() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("LARP_KEPT_CHECK").is_some_and(|v| v == "1"))
    }
    #[cfg(not(feature = "diagnostics"))]
    false
}

/// How many differences [`compare`] says, each with its piece.
const DIFFERENCES_SAID: u64 = 8;
static DIFFERENCES: AtomicU64 = AtomicU64::new(0);

/// The pieces a read for the check detiled (`hashes`) against what filled
/// the found texture: counted compared and different, the first few said.
fn compare(check: &Check, handle: u64, hashes: &[((u32, u32), u64)]) {
    for &((level, slice), hash) in hashes {
        let Some(&(expected, kind, shifted)) = check.expected.as_ref().and_then(|e| e.get(&(level, slice))) else {
            add(CHECK_UNCOMPARED, 1);
            continue;
        };
        add(CHECK_COMPARED, 1);
        if expected == hash {
            continue;
        }
        add(CHECK_DIFFERENT, 1);
        let what = || {
            format!(
                "{:?}: level {level} slice {slice} read by handle {handle:#x} ({:?}, shifted {}) differs from what filled \
                 the found texture there (read by a handle {kind:?}, shifted {shifted})",
                check.name, check.kind, check.shifted
            )
        };
        if DIFFERENCES.fetch_add(1, Relaxed) < DIFFERENCES_SAID {
            tracing::debug!("kept mip textures: the check: {}", what());
        }
        premise(KEPT_DIFFERENT, what);
    }
}

// ---------------------------------------------------------------------------
// Loaded handles.

/// A loaded texture at its place (`tex_init_loaded_q`, replaced whole in
/// the front end): what [`hand_out_loaded`] takes.
#[derive(Clone, Copy, Debug)]
pub struct Loaded {
    /// The title's texture object (its address: a name for the
    /// diagnostics).
    pub texture: usize,
    /// The console description as it stands when the title creates the
    /// texture's resource (the level count cut to what its bytes hold).
    pub desc: [u32; 14],
    /// The texture's bytes in title memory, whole there (a resource's
    /// chunks are read before its place), and their size.
    pub memory: usize,
    pub size: u64,
    /// Maximum prefix the title's CPU row reader can address for this width.
    pub row_prefix_len: usize,
}

/// A loaded handle's own part of its record.
struct Loading {
    /// The texture's memory field names the handle ([`field_names`]), and
    /// whether the front end has said so once (before that the handle lives
    /// whatever names it: the title is creating its resource).
    field: bool,
    told: bool,
    /// The layer's resource objects at the handle that live
    /// (`crate::resource` `at_handle`).
    objects: u32,
    /// Original placed bytes (including padding), or a later reconstruction.
    row_prefix: Option<Arc<[u8]>>,
    /// Detect an object published and released during a readback.
    row_epoch: u64,
    /// Its upload while the drain has not sent it ([`sent`]): where
    /// [`level_image`] reads its levels; and whether the drain has sent its
    /// upload and exchange (its texture is in its resting state from then).
    unsent: Option<Unsent>,
    sent: bool,
    /// A loaded level reader waits here until the worker publishes its upload.
    landing: Option<Arc<Landing>>,
}

impl Loading {
    fn invalidate_rows(&mut self) {
        self.row_prefix = None;
        self.row_epoch = self.row_epoch.wrapping_add(1);
    }
}

/// Completion of a queued detile. Readers wait without the handles' lock.
#[derive(Default)]
struct Landing {
    done: Mutex<bool>,
    woke: Condvar,
}

impl Landing {
    fn finish(&self) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.woke.notify_all();
    }

    fn wait(&self) {
        let done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.woke.wait_while(done, |done| !*done).unwrap_or_else(|e| e.into_inner()));
    }
}

/// A loaded handle's upload memory, kept until its upload is on the queue.
struct Unsent {
    /// Keeps the memory mapped.
    _buffer: ID3D12Resource,
    /// The mapping's start: the footprints' offsets are from there.
    base: *const u8,
    copies: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
}
// SAFETY: the mapping of a live upload buffer the card only reads; it is
// read under the handles' lock.
unsafe impl Send for Unsent {}

thread_local! {
    /// The loaded textures handed out on this thread since its last place
    /// ended ([`placed_pages`]): handle, memory, bytes.
    static NOTES: std::cell::RefCell<Vec<(u64, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Gives a loaded texture a handle at its place. Its full level set shows at
/// once; a worker detiles a snapshot and queues the upload for a later drain.
/// At the end of the place the title's source pages may be given up, so the
/// worker owns the snapshot. If it cannot be staged, detiling runs inline.
/// The texture rests in shader-read and copy-source states. Never returns 0.
pub fn hand_out_loaded(l: &Loaded) -> u64 {
    let _zone = larp_tracy::zone!("mips: a loaded texture handed out");
    add(LOADED_HANDED, 1);
    let key = crate::resource::placed_desc_key(&l.desc);
    let shape = crate::texevents::handle_shape(&key, 0);
    let hosted = shape.as_deref().and_then(Hosted::for_loaded);
    if let Some(ref h) = hosted {
        made_ahead(h);
    }
    let texture = l.texture;
    let bytes: &[u8] = if l.memory == 0 || l.size == 0 {
        &[]
    } else {
        // SAFETY: the title's storage read filled this range before placement.
        unsafe { std::slice::from_raw_parts(l.memory as *const u8, l.size as usize) }
    };
    let prefix_len = l.row_prefix_len.min(bytes.len());
    let row_prefix = (prefix_len != 0).then(|| Arc::from(&bytes[..prefix_len]));
    let range = Range {
        kind: Kind::Whole,
        texinfo: l.texture,
        class: 0,
        desc: l.desc,
        first: 0,
        size: l.size,
        cpu_read: false,
        shifted: false,
        content: None,
    };
    let mut record = Record {
        range,
        key,
        shown: None,
        shown_name: None,
        shown_whole: false,
        shown_hashes: None,
        target: 0,
        changes: VecDeque::new(),
        next_change: 0,
        cpu_slices: BTreeMap::new(),
        cpu_image: None,
        loaded: Some(Box::new(Loading {
            field: false,
            told: false,
            objects: 0,
            row_prefix,
            row_epoch: 0,
            unsent: None,
            sent: false,
            landing: None,
        })),
    };
    let mut job = None;
    let mut upload = None;
    let has_bytes = !bytes.is_empty();
    if let (Some(shape), Some(hosted)) = (&shape, &hosted)
        && has_bytes
    {
        let loading = record.loaded.as_mut().expect("new loaded record");
        record.shown = Some((0, shape.clone(), hosted.clone()));
        if let Some(snapshot) = Snapshot::reserve(bytes) {
            let landing = Arc::new(Landing::default());
            loading.landing = Some(landing.clone());
            job = Some(LoadedDetile { texture, shape: shape.clone(), hosted: hosted.clone(), snapshot, landing });
        } else {
            add(FALLBACK, 1);
            (upload, loading.unsent) = loaded_detile(texture, shape, hosted, bytes);
            loading.sent = upload.is_none();
        }
    } else {
        premise(PLACE, || {
            format!(
                "the layout library knows no console layout of loaded texture {texture:#x}'s description, or it has \
                 no bytes: it is not uploaded"
            )
        });
    }
    let handle = with_mips(|m| {
        let handle = insert(m, record);
        if handle != HANDLE
            && has_bytes
            && let (Some(shape), Some(hosted)) = (shape, hosted)
        {
            if job.is_some() {
                crate::texevents::handle_shows(handle, key, 0, shape, hosted);
            } else {
                // The entry and the inline detile's ops publish together.
                let mut queued = OPS.lock().unwrap_or_else(|e| e.into_inner());
                crate::texevents::handle_shows(handle, key, 0, shape, hosted.clone());
                queued.extend(upload.into_iter().chain([Op::Shows { handle, hosted }]));
            }
        }
        handle
    });
    if handle != HANDLE {
        if let Some(job) = job {
            match send_loaded_detile(handle, job) {
                Ok(()) => add(DEFERRED, 1),
                Err(job) => {
                    add(FALLBACK, 1);
                    run_loaded_detile(handle, job);
                }
            }
        }
        NOTES.with(|n| n.borrow_mut().push((handle, l.memory, l.size as usize)));
    }
    handle
}

/// Staged snapshots may use at most an eighth of the measured free RAM
/// or commit headroom, whichever is lower, up to 256 MiB.
const STAGED_MAX: u64 = 256 << 20;
static STAGED: AtomicUsize = AtomicUsize::new(0);

fn staged_cap() -> usize {
    crate::host::available_physical_ram()
        .into_iter()
        .chain(crate::host::available_commit_headroom())
        .min()
        .map_or(0, |free| (free / 8).min(STAGED_MAX) as usize)
}

struct Snapshot(Vec<u8>);

impl Snapshot {
    fn reserve(bytes: &[u8]) -> Option<Self> {
        let cap = staged_cap();
        STAGED
            .fetch_update(Relaxed, Relaxed, |used| used.checked_add(bytes.len()).filter(|&next| next <= cap))
            .ok()?;
        let mut snapshot = Vec::new();
        if snapshot.try_reserve_exact(bytes.len()).is_err() {
            STAGED.fetch_sub(bytes.len(), Relaxed);
            return None;
        }
        snapshot.extend_from_slice(bytes);
        Some(Self(snapshot))
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let len = self.0.len();
        drop(std::mem::take(&mut self.0));
        STAGED.fetch_sub(len, Relaxed);
    }
}

struct LoadedDetile {
    texture: usize,
    shape: Arc<Shape>,
    hosted: Arc<Hosted>,
    snapshot: Snapshot,
    landing: Arc<Landing>,
}

fn send_loaded_detile(handle: u64, job: LoadedDetile) -> Result<(), LoadedDetile> {
    static WORKER: OnceLock<Option<mpsc::Sender<(u64, LoadedDetile)>>> = OnceLock::new();
    let sender = WORKER.get_or_init(|| {
        let (send, receive) = mpsc::channel();
        match std::thread::Builder::new().name("larp-detile".into()).spawn(move || {
            if std::panic::catch_unwind(crate::host::frame_thread).is_err() {
                tracing::warn!("mips: detile worker frame-thread setup panicked");
            }
            for (handle, job) in receive {
                run_loaded_detile(handle, job);
            }
        }) {
            Ok(_) => Some(send),
            Err(error) => {
                tracing::warn!(%error, "mips: loaded texture detiling falls back to the placing thread");
                None
            }
        }
    });
    match sender {
        Some(sender) => sender.send((handle, job)).map_err(|mpsc::SendError((_, job))| job),
        None => Err(job),
    }
}

fn run_loaded_detile(handle: u64, job: LoadedDetile) {
    let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if with_mips(|m| record(m, handle).is_ok()) {
            let (upload, unsent) = loaded_detile(job.texture, &job.shape, &job.hosted, &job.snapshot.0);
            publish_loaded_detile(handle, &job.hosted, upload, unsent);
        }
    }));
    if finished.is_err() {
        tracing::warn!(handle, "mips: loaded texture detiling panicked");
        publish_loaded_detile(handle, &job.hosted, None, None);
    }
    job.landing.finish();
}

fn publish_loaded_detile(handle: u64, hosted: &Arc<Hosted>, upload: Option<Op>, unsent: Option<Unsent>) {
    with_mips(|m| {
        if let Ok(r) = record(m, handle)
            && let Some(loading) = r.loaded.as_mut()
            && loading.landing.is_some()
        {
            // Without an upload, a woken level reader goes straight to the
            // card, even if the drain has yet to send Shows.
            loading.sent = upload.is_none();
            loading.unsent = unsent;
            loading.landing = None;
            queue(upload.into_iter().chain([Op::Shows { handle, hosted: hosted.clone() }]));
        }
    });
}

fn loaded_detile(texture: usize, shape: &Arc<Shape>, hosted: &Arc<Hosted>, bytes: &[u8]) -> (Option<Op>, Option<Unsent>) {
    let layout = shape.layout();
    let mips = layout.desc.mips;
    let d = detile(shape, hosted, (0, mips), 0, bytes, false, None, LOADED_BYTES, false, false);
    let slices = if layout.desc.dimension == larp_formats::texture::Dimension::Tex3d { 1 } else { layout.slices };
    let missing = ((mips * slices) as usize).saturating_sub(d.done.len());
    if d.misplaced || missing > 0 {
        premise(PLACE, || {
            format!(
                "loaded texture {texture:#x}: {missing} of its (level, slice) pieces are not in its {:#x} bytes \
                 where the layout puts them (size {:#x}): not uploaded",
                bytes.len(), layout.size
            )
        });
    }
    let unsent = if let Some(Op::Upload { buffer, copies, .. }) = &d.upload {
        made_ahead(hosted);
        Some(Unsent { _buffer: buffer.clone(), base: d.base, copies: copies.clone() })
    } else {
        None
    };
    (d.upload, unsent)
}

/// Whether `handle` is a loaded handle that lives.
pub fn is_loaded(handle: u64) -> bool {
    with_mips(|m| record(m, handle).is_ok_and(|r| r.loaded.is_some()))
}

/// Whether the texture's memory field names loaded handle `handle`: true
/// when `tex_create_d3d_resource` has returned and kept it there, false
/// when it has not (it kept 0, or took a committed way) and from the
/// replaced `tex_release`. The handle is released when neither the field
/// nor an object of the layer's names it any more; one that nothing names
/// when the front end first says is counted. Idempotent; a handle of the
/// other kind, or one not known, is left alone.
pub fn field_names(handle: u64, names: bool) {
    with_mips(|m| {
        let Ok(r) = record(m, handle) else { return };
        let Some(l) = r.loaded.as_mut() else { return };
        let first = !l.told;
        l.told = true;
        l.field = names;
        if l.field || l.objects > 0 {
            return;
        }
        if first {
            add(UNNAMED, 1);
        }
        add(LOADED_RELEASED, 1);
        free(m, handle);
    });
}

/// The answer to an object asked for at a handle (`crate::resource`
/// `create_at_address`, device method 0x428).
pub(crate) enum AtHandle {
    /// A mip handle, or one not known: success with no object, as before.
    Mip,
    /// A loaded handle: an object whose texture is this one, in this
    /// resting state (a host resource state).
    Loaded(ID3D12Resource, u32),
    /// Refused (said).
    Refused,
}

/// An object of description `words` in initial layout `layout` (the title's
/// barrier layout) asked for at `handle`. At a loaded handle the object
/// names the handle from here until [`object_gone`] (also when its texture
/// cannot be made: then it is gone here).
pub(crate) fn object_asked(handle: u64, words: &[u32; 14], layout: u32) -> AtHandle {
    let hosted = with_mips(|m| {
        let r = match record(m, handle) {
            Ok(r) => r,
            Err(kind) => {
                add(OBJECTS_ASKED, 1);
                premise(kind, || format!("a resource object asked for at {handle:#x}"));
                return Err(AtHandle::Mip);
            }
        };
        if r.loaded.is_none() {
            add(OBJECTS_ASKED, 1);
            return Err(AtHandle::Mip);
        }
        let texinfo = r.range.texinfo;
        // The description's layout word (11) names how the memory at the
        // address is tiled. The title leaves it 0 where the place named
        // one, in the place's own tracked path (`tex_create_d3d_resource`,
        // its description made with no swizzle allowed, 0x14193E066) and in
        // the promotion of a placed texture
        // (`tex_ensure_d3d_resource_at_address` 0x1456F7FC0): the object is
        // of the same texels, which the handle's texture holds detiled, so
        // a 0 there is the handle's own.
        let mut asked = crate::resource::placed_desc_key(words);
        if asked[11] == 0 {
            asked[11] = r.key[11];
        }
        if asked != r.key {
            premise(OTHER_DESC, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x} (texture {texinfo:#x}) with description \
                     {words:x?}, not the handle's {:x?}: refused",
                    r.key
                )
            });
            return Err(AtHandle::Refused);
        }
        // The layouts that write: render target, unordered access, depth
        // write, copy and resolve destination, and the queue-specific
        // unordered access and copy destination ones.
        const WRITES: [u32; 9] = [2, 3, 4, 8, 10, 20, 23, 26, 29];
        if WRITES.contains(&layout) {
            premise(LAYOUT, || {
                format!(
                    "a resource object asked for at loaded handle {handle:#x} (texture {texinfo:#x}) in layout {layout}, \
                     which writes"
                )
            });
        }
        let Some((_, _, hosted)) = r.shown.clone() else {
            premise(PLACE, || format!("a resource object asked for at loaded handle {handle:#x}, which has no texture: refused"));
            return Err(AtHandle::Refused);
        };
        if let Some(l) = r.loaded.as_mut() {
            l.objects += 1;
        }
        Ok(hosted)
    });
    let hosted = match hosted {
        Ok(hosted) => hosted,
        Err(answer) => return answer,
    };
    // Made outside the handles' lock (the object names the handle already,
    // so it lives meanwhile).
    match hosted.texture(crate::texevents::Maker::Slot) {
        Some(texture) => {
            // The reference acquired above pins the record. Invalidate before
            // publishing the object, even if it starts in a read-only layout.
            with_mips(|m| {
                if let Ok(r) = record(m, handle)
                    && let Some(l) = r.loaded.as_mut()
                {
                    l.invalidate_rows();
                }
            });
            add(OBJECTS_MADE, 1);
            AtHandle::Loaded(texture.clone(), hosted.rest().0 as u32)
        }
        None => {
            premise(PLACE, || format!("a resource object asked for at loaded handle {handle:#x}, whose texture the host did not make: refused"));
            object_gone(handle);
            AtHandle::Refused
        }
    }
}

/// The layer's object at loaded handle `handle` is gone (the title's last
/// Release landed, or the object was refused): it names the handle no
/// more.
pub(crate) fn object_gone(handle: u64) {
    with_mips(|m| {
        let Ok(r) = record(m, handle) else { return };
        let Some(l) = r.loaded.as_mut() else { return };
        l.objects = l.objects.saturating_sub(1);
        if !l.told || l.field || l.objects > 0 {
            return;
        }
        add(LOADED_RELEASED, 1);
        free(m, handle);
    });
}

/// The title mapped the layer's object at loaded handle `handle`: it is
/// given the handle, which faults where it is used as an address.
pub(crate) fn object_mapped(handle: u64) {
    premise(MAPPED, || format!("the resource object at loaded handle {handle:#x} was mapped: given the handle"));
}

/// A texture view (`view`) or object of the title's, of description `desc`,
/// at `address` in the streaming arena. A resource's texture there is a
/// loaded texture, at its handle; the title's kind-3 external allocations
/// are in the arena too and hold textures of their own at their address
/// (the video planes, the composed sets, the render targets made in them),
/// which no place
/// covers. So the premise is broken by a texture in a resource's physical
/// chunk: one already placed (a streamed final range,
/// `crate::streamed::placed`), or one this thread's place is making, which
/// is known only at its end ([`placed_arena_textures`]): the texture is
/// noted for this thread until then.
pub(crate) fn arena_texture(address: u64, view: bool, desc: &[u32; 14]) {
    if crate::finals::in_class(crate::finals::Class::Streamed, address as usize) {
        in_chunk(address, view, desc);
        return;
    }
    ARENA_NOTES.with(|n| {
        let mut n = n.borrow_mut();
        if n.len() == ARENA_NOTED {
            n.pop_front();
        }
        n.push_back((address, view, *desc));
    });
}

/// At the end of a place on this thread (`crate::streamed::placed`, with
/// the place's physical chunks): the arena textures noted on this thread
/// since its last place that lie in one of them break the premise; the
/// notes go, whatever they were.
pub(crate) fn placed_arena_textures(chunks: &[(usize, usize)]) {
    let notes = ARENA_NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
    for (address, view, desc) in notes {
        let at = address as usize;
        if chunks.iter().any(|&(c, n)| at >= c && at - c < n) {
            in_chunk(address, view, &desc);
        }
    }
}

/// A texture of the title's in a resource's chunk ([`arena_texture`]).
/// Beside the premise's count, each kind and description is said the first
/// time it is seen, so a run names what the title makes there (the first
/// [`ARENA_SAID`] of them).
fn in_chunk(address: u64, view: bool, desc: &[u32; 14]) {
    let kind = if view { "view" } else { "object" };
    premise(ARENA, || format!("a texture {kind} at {address:#x}, in a resource's chunk, of description {desc:x?}"));
    let mut seen = ARENA_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < ARENA_SAID && seen.insert((view, *desc)) {
        tracing::debug!(
            "mip handles: a texture {kind} in a resource's chunk of a description not seen there before \
             (number {} of at most {ARENA_SAID} said): at {address:#x}, description {desc:x?}",
            seen.len()
        );
    }
}

/// How many distinct textures in a resource's chunk [`in_chunk`] says.
const ARENA_SAID: usize = 64;
static ARENA_SEEN: Mutex<BTreeSet<(bool, [u32; 14])>> = Mutex::new(BTreeSet::new());

/// The arena textures a thread notes at most until its next place ends:
/// the oldest go first (a thread that never places, a view writer, holds
/// no more).
const ARENA_NOTED: usize = 256;

thread_local! {
    /// The arena textures not in a placed chunk made on this thread since
    /// its last place ended ([`arena_texture`]): address, view, description.
    static ARENA_NOTES: std::cell::RefCell<VecDeque<(u64, bool, [u32; 14])>> =
        const { std::cell::RefCell::new(VecDeque::new()) };
}

/// Uploaded levels can be read on the card after their command list
/// is submitted. Apply the exchanges in order under one lock per batch
/// (larpcity/larp#5698), without deferring a mark past a later upload.
pub(crate) fn sent(handles: &[u64]) {
    if handles.is_empty() {
        return;
    }
    with_mips(|m| {
        for &handle in handles {
            if let Ok(r) = record(m, handle)
                && let Some(l) = r.loaded.as_mut()
            {
                l.unsent = None;
                l.sent = true;
            }
        }
    });
}

/// A reader's plain image of title level `level` of loaded handle
/// `handle`'s texture: tight rows (of blocks), slices in order. From its
/// upload memory after any deferred detile finishes and while the drain
/// has not sent its upload; else copied into a read-back buffer by the
/// layer's own list on the graphics queue, behind the upload, which this
/// thread waits for (`Host::read_now`). The texture is in its resting
/// state, which a copy reads, as no list moves a texture with no object.
/// None, with the premise said: not a live loaded handle, a texture with a
/// resource object (its state is the title's lists'), a level not held.
pub fn level_image(handle: u64, level: u32) -> Option<CpuImage> {
    read_level(handle, level, false).ok()
}

/// Row reconstruction needs the failure reason for its per-handle warning.
/// Other CPU readers only need the existing per-kind diagnostic.
fn read_level(handle: u64, level: u32, detail: bool) -> Result<CpuImage, String> {
    let _zone = larp_tracy::zone!("mips: a loaded level's image");
    enum Got {
        Image(CpuImage),
        Card(Arc<Hosted>, Plan),
        Wait(Arc<Landing>),
    }
    let look = || with_mips(|m| {
        let r = record(m, handle).map_err(|kind| unread(kind, detail, || format!("level_image({handle:#x}, {level})")))?;
        let texinfo = r.range.texinfo;
        let Some(l) = r.loaded.as_ref() else {
            return Err(unread(OTHER_KIND, detail, || format!("level_image({handle:#x}, {level}) of a mip handle")));
        };
        if l.objects > 0 {
            return Err(unread(READ_OBJECT, detail, || {
                format!("level {level} of loaded texture {texinfo:#x} (handle {handle:#x}) asked for: it has a resource object")
            }));
        }
        let Some((_, shape, hosted)) = r.shown.clone() else {
            return Err(unread(NOT_READ, detail, || format!("level {level} of loaded handle {handle:#x} asked for: it has no texture")));
        };
        if let Some(landing) = &l.landing {
            return Ok(Got::Wait(landing.clone()));
        }
        let Some(plan) = plan(&shape, &hosted, level) else {
            return Err(unread(NOT_READ, detail, || format!("level {level} of loaded handle {handle:#x} asked for: it does not hold it")));
        };
        match &l.unsent {
            Some(u) => {
                // Each piece where the detiling put it.
                let mut at = Vec::with_capacity(plan.parts.len());
                for &(sub, _) in &plan.parts {
                    let Some(&(_, f)) = u.copies.iter().find(|c| c.0 == sub) else {
                        return Err(unread(NOT_READ, detail, || {
                            format!("level {level} of loaded handle {handle:#x} asked for: subresource {sub} was not detiled")
                        }));
                    };
                    at.push((sub, f));
                }
                // SAFETY: the upload memory's mapping holds each footprint
                // (the buffer is kept under the lock held here).
                let bytes = unsafe { tight(u.base, &at, plan.rows, plan.row_bytes) };
                add(IMAGES_UPLOAD, 1);
                Ok(Got::Image(plan.image(bytes)))
            }
            None if l.sent => Ok(Got::Card(hosted, plan)),
            None => Err(unread(NOT_READ, detail, || format!("level {level} of loaded handle {handle:#x} asked for: it had no upload memory"))),
        }
    });
    let (hosted, plan) = loop {
        match look()? {
            Got::Image(image) => return Ok(image),
            Got::Card(hosted, plan) => break (hosted, plan),
            Got::Wait(landing) => {
                let began = std::time::Instant::now();
                landing.wait();
                add(LANDING_US, began.elapsed().as_micros() as u64);
            }
        }
    };
    let began = std::time::Instant::now();
    let host = crate::host::host();
    let texture = hosted.made();
    let read = host.zip(texture).and_then(|(host, texture)| host.read_now(texture, &plan.parts, plan.total));
    add(WAIT_US, began.elapsed().as_micros() as u64);
    let Some(bytes) = read else {
        let cause = if host.is_none() {
            "there is no host"
        } else if texture.is_none() && hosted.unmade() {
            "host texture creation failed"
        } else if texture.is_none() {
            "its texture is not made"
        } else {
            "the copy or its wait failed"
        };
        return Err(unread(NOT_READ, detail, || {
            format!("level {level} of loaded handle {handle:#x} could not be read back from the card ({cause})")
        }));
    };
    add(IMAGES_CARD, 1);
    // SAFETY: the read-back buffer's bytes hold each footprint.
    let bytes = unsafe { tight(bytes.as_ptr(), &plan.parts, plan.rows, plan.row_bytes) };
    Ok(plan.image(bytes))
}

/// The start of a loaded texture's memory for the linear CPU row reader.
/// A short placement can still contain a complete row terminated early.
/// Otherwise, if the prefix is unavailable, rebuild the requested levels
/// with their original layout. Only successful reads are cached.
pub fn memory_start(handle: u64, len: usize) -> Result<Arc<[u8]>, String> {
    enum Source {
        Saved(Arc<[u8]>),
        Rebuild(Arc<Shape>, u64),
    }
    let source = with_mips(|m| {
        let r = record(m, handle).map_err(|kind| unread(kind, true, || format!("reading rows of handle {handle:#x}")))?;
        let Some(l) = &r.loaded else {
            return Err(unread(OTHER_KIND, true, || format!("reading rows of mip handle {handle:#x}")));
        };
        if let Some(bytes) = &l.row_prefix
            && bytes.len() >= len.min(r.range.size as usize)
        {
            return Ok(Source::Saved(bytes.clone()));
        }
        if l.objects > 0 {
            return Err(unread(READ_OBJECT, true, || format!("loaded handle {handle:#x} has a resource object")));
        }
        let Some((_, shape, _)) = &r.shown else {
            return Err(unread(NOT_READ, true, || format!("loaded handle {handle:#x} has no texture")));
        };
        Ok(Source::Rebuild(shape.clone(), l.row_epoch))
    })?;
    let (shape, epoch) = match source {
        Source::Saved(bytes) => return Ok(bytes),
        Source::Rebuild(shape, epoch) => (shape, epoch),
    };
    let _zone = larp_tracy::zone!("mips: a loaded texture's memory rebuilt");
    let layout = shape.layout();
    let len = len.min(layout.size as usize);
    let three_d = layout.desc.dimension == larp_formats::texture::Dimension::Tex3d;
    let slices = if three_d { 1 } else { layout.slices };
    let mut tiled = vec![0u8; layout.size as usize];
    for level in 0..layout.desc.mips.min(layout.mips.len() as u32) {
        let mut image = None;
        for slice in 0..slices {
            if place(layout, level, slice).0 >= len as u64 {
                continue;
            }
            let i: &CpuImage = match image {
                Some(ref i) => i,
                None => image.insert(read_level(handle, level, true)?),
            };
            let slice_bytes = i.row_bytes as usize * i.rows as usize;
            let rows = if three_d { i.bytes.get(..) } else { i.bytes.get(slice as usize * slice_bytes..) };
            let put = rows.map(|rows| layout.tile(&mut tiled, level, slice, rows, i.row_bytes as usize, slice_bytes));
            if !matches!(put, Some(Ok(()))) {
                return Err(unread(NOT_READ, true, || {
                    format!("the memory of loaded handle {handle:#x} asked for: level {level} of slice {slice} is not put back by its layout ({put:?})")
                }));
            }
        }
    }
    let bytes: Arc<[u8]> = Arc::from(&tiled[..len]);
    // Readback ran without the handles' lock. Never repopulate the cache
    // if an object could have changed the texture in the meantime.
    with_mips(|m| {
        let r = record(m, handle).map_err(|kind| unread(kind, true, || format!("finishing row read of handle {handle:#x}")))?;
        let Some(l) = &mut r.loaded else {
            return Err(unread(OTHER_KIND, true, || format!("finishing row read of mip handle {handle:#x}")));
        };
        if l.row_epoch != epoch {
            return Err(unread(READ_OBJECT, true, || format!("loaded handle {handle:#x} changed during row readback")));
        }
        if l.row_prefix.as_ref().is_none_or(|old| old.len() < bytes.len()) {
            l.row_prefix = Some(bytes.clone());
        }
        Ok(bytes)
    })
}

/// A level's subresources, one per slice, and their footprints packed in a
/// read-back buffer of `total` bytes; the rows of each depth slice of a
/// subresource and the bytes of a row with no padding; the level's size.
struct Plan {
    parts: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
    total: u64,
    rows: u32,
    row_bytes: u32,
    width: u32,
    height: u32,
    depth: u32,
}

impl Plan {
    fn image(&self, bytes: Vec<u8>) -> CpuImage {
        CpuImage {
            bytes: bytes.into(),
            width: self.width,
            height: self.height,
            depth: self.depth,
            row_bytes: self.row_bytes,
            rows: self.rows,
        }
    }
}

/// The [`Plan`] of title level `level` of `hosted` (of `shape`).
fn plan(shape: &Shape, hosted: &Hosted, level: u32) -> Option<Plan> {
    let host = crate::host::host()?;
    let d = hosted.desc();
    let three_d = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let slices = if three_d { 1 } else { u32::from(d.DepthOrArraySize).max(1) };
    let (base, _) = shape.levels();
    let mut parts = Vec::with_capacity(slices as usize);
    let (mut total, mut rows, mut row_bytes) = (0u64, 0u32, 0u64);
    for slice in 0..slices {
        let sub = subresource(shape, hosted, level, slice)?;
        let mut f = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut bytes = 0u64;
        total = total.next_multiple_of(PLACEMENT);
        // SAFETY: outputs for one subresource.
        unsafe {
            host.device.GetCopyableFootprints(d, sub, 1, total, Some(&mut f), Some(&mut rows), Some(&mut row_bytes), Some(&mut bytes));
        }
        if bytes == u64::MAX || bytes == 0 {
            return None;
        }
        total += bytes;
        parts.push((sub, f));
    }
    let host_level = level.checked_sub(base)?;
    let depth = if three_d { (u32::from(d.DepthOrArraySize) >> host_level).max(1) } else { slices };
    Some(Plan {
        parts,
        total,
        rows,
        row_bytes: u32::try_from(row_bytes).ok()?,
        width: u32::try_from((d.Width >> host_level).max(1)).ok()?,
        height: (d.Height >> host_level).max(1),
        depth,
    })
}

/// The pieces `parts` (footprints from `base`) as one plain image: per
/// piece, per depth slice, `rows` rows of `row_bytes`.
///
/// # Safety
/// `base` holds every footprint.
unsafe fn tight(base: *const u8, parts: &[(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)], rows: u32, row_bytes: u32) -> Vec<u8> {
    let (rows, row_bytes) = (rows as usize, row_bytes as usize);
    let mut out = Vec::with_capacity(parts.iter().map(|(_, f)| f.Footprint.Depth as usize * rows * row_bytes).sum());
    for (_, f) in parts {
        let pitch = f.Footprint.RowPitch as usize;
        for row in 0..f.Footprint.Depth as usize * rows {
            // SAFETY: the caller's.
            let from = unsafe { std::slice::from_raw_parts(base.add(f.Offset as usize + row * pitch), row_bytes) };
            out.extend_from_slice(from);
        }
    }
    out
}

/// At the end of a place on this thread (`crate::streamed::placed`, with
/// the place's chunks, title addresses and bytes): the 4 KiB pages of the
/// streaming arena that lie wholly inside the ranges of the loaded
/// textures handed out on this thread since its last place, ranges that
/// touch taken as one, sorted and apart. A range is taken only while its
/// handle lives and when it lies inside one of the chunks and the arena;
/// the thread's notes go here whatever they were.
pub(crate) fn placed_pages(chunks: &[(usize, usize)]) -> Vec<(usize, usize)> {
    const SMALL: usize = 4096;
    let notes = NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
    if notes.is_empty() {
        return Vec::new();
    }
    let live: Vec<bool> = with_mips(|m| notes.iter().map(|&(h, ..)| record(m, h).is_ok_and(|r| r.loaded.is_some())).collect());
    let mut ranges = Vec::with_capacity(notes.len());
    for (&(_, at, len), live) in notes.iter().zip(live) {
        if !crate::pager::in_arena(at, len.max(1)) {
            add(OUTSIDE_ARENA, 1);
            add(OUTSIDE_BYTES, len as u64);
            continue;
        }
        if !live || !chunks.iter().any(|&(c, n)| at >= c && at + len <= c + n) {
            add(NOTES_UNUSED, 1);
            continue;
        }
        ranges.push((at, at + len));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let noted: usize = merged.iter().map(|&(a, b)| b - a).sum();
    let pages: Vec<(usize, usize)> = merged
        .into_iter()
        .filter_map(|(a, b)| {
            let (a, b) = (a.next_multiple_of(SMALL), b / SMALL * SMALL);
            (a < b).then_some((a, b))
        })
        .collect();
    let given: usize = pages.iter().map(|&(a, b)| b - a).sum();
    add(SHARED_BYTES, (noted - given) as u64);
    pages
}

/// Bytes of loaded textures' pages given up since the start ([`given_up`]),
/// in every build.
static GIVEN_UP: AtomicU64 = AtomicU64::new(0);

/// The pages [`placed_pages`] gave were given up to the system: `discarded`
/// bytes by `DiscardVirtualMemory`, `reset` by `MEM_RESET`, `refused` by
/// neither (said once).
pub(crate) fn given_up(discarded: u64, reset: u64, refused: u64) {
    GIVEN_UP.fetch_add(discarded + reset, Relaxed);
    add(DISCARDED_BYTES, discarded);
    add(RESET_BYTES, reset);
    if refused > 0 {
        premise(NOT_GIVEN, || format!("{refused:#x} bytes of loaded textures' pages the system would not take back"));
    }
}

/// [`GIVEN_UP`].
pub(crate) fn given_up_bytes() -> u64 {
    GIVEN_UP.load(Relaxed)
}

/// The premises ([`premise`]): a handle not known (not of a handle's
/// shape, or never handed out); used after its release; a view or object
/// of another description than the handle's; bytes landing past a
/// buffer, at a handle, or twice in a buffer (requests that overlap); a
/// buffer never completed; a level's place in the layout disagreeing with a read
/// or a loaded texture's bytes; a read or issue with no change open; a
/// handle of one kind used as the other; an object at a loaded handle in a
/// layout that writes; a loaded handle's object mapped; a texture view or
/// object in the streaming arena; a CPU reader's texture with an object; a
/// level not read back; pages the system would not take back; of the kept
/// textures (module comment): a mip texture with no name; a name found
/// with another description; a read of a change answered from the store; a
/// piece detiled again that differs from what filled the found texture; no
/// budget reported for the card.
const UNKNOWN: usize = 0;
const STALE: usize = 1;
const OTHER_DESC: usize = 2;
const OUTSIDE: usize = 3;
const UNLANDED: usize = 4;
const PLACE: usize = 5;
const NO_CHANGE: usize = 6;
const OTHER_KIND: usize = 7;
const LAYOUT: usize = 8;
const MAPPED: usize = 9;
const ARENA: usize = 10;
const READ_OBJECT: usize = 11;
const NOT_READ: usize = 12;
const NOT_GIVEN: usize = 13;
const KEPT_UNNAMED: usize = 14;
const KEPT_OTHER_DESC: usize = 15;
const KEPT_READ: usize = 16;
const KEPT_DIFFERENT: usize = 17;
const KEPT_NO_BUDGET: usize = 18;
const PREMISES: usize = 19;
const PREMISE_NAMES: [&str; PREMISES] = [
    "a handle not known",
    "a handle used after its release",
    "a view or an object of another description than the handle's",
    "bytes landing past a transient buffer, at a handle, or twice in a buffer",
    "a buffer never completed (a view of levels whose reads have not landed, a release with reads to land, a failed read)",
    "a level's place in the layout disagreeing with a read's or a loaded texture's bytes or size",
    "a read or an issue with no change open",
    "a handle of one kind used as the other (a mip handle's call with a loaded handle, or the reverse)",
    "a resource object at a loaded handle asked for in a layout that writes",
    "a loaded handle's resource object mapped",
    "a texture view or object in a resource's chunk of the streaming arena (must be none: loaded textures are at their handles)",
    "a CPU reader's loaded texture with a resource object (its state is the title's lists')",
    "a loaded texture's level not read back",
    "loaded textures' pages the system would not take back",
    "a mip texture with no name (no file record for its texinfo, or the texinfo before its file's table): never kept",
    "a name found in the store with another description than the change's (the name does not name one texture)",
    "a read made for a change answered from the store",
    "a piece of a found texture detiled again differs from what filled it (LARP_KEPT_CHECK; expected 0)",
    "no budget reported for the card's memory (nothing is kept)",
];
/// Since the start, in every build.
static WRONG: [AtomicU64; PREMISES] = [const { AtomicU64::new(0) }; PREMISES];

/// A premise of the design found wrong: counted, said once per kind (with
/// `what`), in every build.
fn premise(kind: usize, what: impl FnOnce() -> String) {
    if WRONG[kind].fetch_add(1, Relaxed) == 0 {
        tracing::warn!(
            "mip handles: a premise is wrong: {}: {} (said once; counted in the line \"mip handles: premises\")",
            PREMISE_NAMES[kind],
            what()
        );
    }
}

/// Always count and report the premise. Format repeated failures only
/// when the caller needs the reason for a specific handle.
fn unread(kind: usize, detail: bool, what: impl FnOnce() -> String) -> String {
    if !detail {
        premise(kind, what);
        return String::new();
    }
    let what = what();
    let whole = format!("{}: {what}", PREMISE_NAMES[kind]);
    premise(kind, || what);
    whole
}

// Per-frame counts (diagnostics builds).
const HANDED_WHOLE: usize = 0;
const HANDED_IN_PLACE: usize = 1;
const GROWN: usize = 2;
const SHRUNK: usize = 3;
const RELEASED: usize = 4;
const READS: usize = 5;
const READ_BYTES: usize = 6;
const DETILED_BYTES: usize = 7;
const CARD_COPIES: usize = 8;
const CARD_BYTES: usize = 9;
const VIEWS: usize = 10;
const VIEWS_DEVICE: usize = 11;
const EXCHANGED: usize = 12;
const SLOTS_REMADE: usize = 13;
const OBJECTS_ASKED: usize = 14;
const NO_UPLOAD: usize = 15;
const NOT_DETILED: usize = 16;
const LOADED_HANDED: usize = 17;
const LOADED_RELEASED: usize = 18;
const LOADED_BYTES: usize = 19;
const UNNAMED: usize = 20;
const OBJECTS_MADE: usize = 21;
const IMAGES_UPLOAD: usize = 22;
const IMAGES_CARD: usize = 23;
const WAIT_US: usize = 24;
const DISCARDED_BYTES: usize = 25;
const RESET_BYTES: usize = 26;
const SHARED_BYTES: usize = 27;
const OUTSIDE_ARENA: usize = 28;
const OUTSIDE_BYTES: usize = 29;
const NOTES_UNUSED: usize = 30;
const FROM_SHOWN: usize = 31;
const FROM_KEPT: usize = 32;
const NOT_FOUND: usize = 33;
const READS_SAVED: usize = 34;
const READ_BYTES_SAVED: usize = 35;
const KEPT_ENTERED: usize = 36;
const DROPPED: usize = 37;
const DROPPED_BYTES: usize = 38;
const SUPERSEDED: usize = 39;
const NOT_INDEXED: usize = 40;
const CHECK_COMPARED: usize = 41;
const CHECK_DIFFERENT: usize = 42;
const CHECK_UNCOMPARED: usize = 43;
const EARLY_MADE: usize = 44;
const EARLY_NOT_MADE: usize = 45;
const EARLY_ALREADY: usize = 46;
const EARLY_UNHELD: usize = 47;
const EARLY_HELD_BACK: usize = 48;
const EARLY_FULL: usize = 49;
const EARLY_NO_THREAD: usize = 50;
const EARLY_PANICKED: usize = 51;
const DEFERRED: usize = 52;
const FALLBACK: usize = 53;
const LANDING_US: usize = 54;
const COARSER_RETIRED: usize = 55;
const COUNTS: usize = 56;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[inline]
fn add(i: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    FRAME[i].fetch_add(n, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (i, n, &FRAME);
}

/// The drain made `n` slots showing a handle again (`Host::texture_send`).
pub(crate) fn remade(n: u64) {
    add(SLOTS_REMADE, n);
}

/// The periodic line, beside the allocator's (`crate::host`): in a
/// diagnostics build the handles' counts per frame; in every build the
/// premises found wrong since the start, when one of the counts moved since
/// the line last said them.
pub(crate) fn line(frames: f64) {
    #[cfg(feature = "diagnostics")]
    {
        let c: [f64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed) as f64 / frames);
        let mb = |i: usize| c[i] / 1e6;
        if c.iter().any(|&n| n > 0.0) {
            let (live, buffers) = with_mips(|m| (m.slots.iter().filter(|s| s.record.is_some()).count(), m.buffers.len()));
            tracing::debug!(
                "mip handles per frame: handed out {:.2} whole, {:.2} in place; level sets grown {:.2}, shrunk {:.2}; \
                 released {:.2}; reads into transient buffers {:.2}, {:.2} MB; detiled {:.2} MB (reads with no upload \
                 memory {:.2}, slices not detiled {:.2}); card copies {:.1} subresources, {:.2} MB; views of handles \
                 {:.1}, through device 0x230 {:.2}; textures exchanged {:.2}, slots made again {:.1}; resource \
                 objects asked for at a handle {:.2}; now {live} handles, {buffers} buffers waiting for bytes",
                c[HANDED_WHOLE],
                c[HANDED_IN_PLACE],
                c[GROWN],
                c[SHRUNK],
                c[RELEASED],
                c[READS],
                mb(READ_BYTES),
                mb(DETILED_BYTES),
                c[NO_UPLOAD],
                c[NOT_DETILED],
                c[CARD_COPIES],
                mb(CARD_BYTES),
                c[VIEWS],
                c[VIEWS_DEVICE],
                c[EXCHANGED],
                c[SLOTS_REMADE],
                c[OBJECTS_ASKED],
            );
            let images = c[IMAGES_CARD].max(f64::MIN_POSITIVE);
            tracing::debug!(
                "loaded handles per frame: handed out {:.2}, released {:.2} ({:.2} named by nothing when made); detiled {:.2} MB ({:.2} queued, {:.2} inline, {:.3} ms waiting); {:.2} MB staged; resource objects made at a handle {:.2}; level images from upload memory {:.2}, read back from the card {:.2} (waited {:.3} ms each); pages given up {:.3} MB (discarded {:.3}, reset {:.3}); texture bytes on shared pages {:.3} MB; textures outside the arena {:.2} ({:.3} MB); noted textures not taken (released, or outside the place's chunks) {:.2}",
                c[LOADED_HANDED],
                c[LOADED_RELEASED],
                c[UNNAMED],
                mb(LOADED_BYTES),
                c[DEFERRED],
                c[FALLBACK],
                c[LANDING_US] / 1e3,
                STAGED.load(Relaxed) as f64 / 1e6,
                c[OBJECTS_MADE],
                c[IMAGES_UPLOAD],
                c[IMAGES_CARD],
                c[WAIT_US] / 1e3 / images,
                mb(DISCARDED_BYTES) + mb(RESET_BYTES),
                mb(DISCARDED_BYTES),
                mb(RESET_BYTES),
                mb(SHARED_BYTES),
                c[OUTSIDE_ARENA],
                mb(OUTSIDE_BYTES),
                c[NOTES_UNUSED],
            );
        }
        if (EARLY_MADE..=EARLY_PANICKED).any(|i| c[i] > 0.0) {
            let (undrained, most) = crate::texevents::early_undrained();
            tracing::debug!(
                "mip handles' textures made early per frame: made {:.2}, no memory {:.2}, already {:.2}, unheld {:.2}; held back {:.2}, full {:.2}, no thread {:.2}, panics {:.2}; undrained {undrained}, most {most}",
                c[EARLY_MADE],
                c[EARLY_NOT_MADE],
                c[EARLY_ALREADY],
                c[EARLY_UNHELD],
                c[EARLY_HELD_BACK],
                c[EARLY_FULL],
                c[EARLY_NO_THREAD],
                c[EARLY_PANICKED],
            );
        }
        let (kept, kept_bytes, stored) = with_mips(|m| (m.store.kept.len(), m.store.kept_bytes, m.store.by_name.len()));
        let found = [FROM_SHOWN, FROM_KEPT, NOT_FOUND, KEPT_ENTERED, DROPPED, CHECK_COMPARED, CHECK_UNCOMPARED];
        if kept > 0 || found.iter().any(|&i| c[i] > 0.0) {
            let card = crate::cardmem::figures().map_or("not reported".to_owned(), |f| {
                let heaps = crate::texheap::bytes().map_or(String::new(), |[heaps, taken]| {
                    format!(
                        "; the host textures' heaps: {} MB, {} MB of them free ({} MB asked free by the budget now)",
                        heaps >> 20,
                        heaps.saturating_sub(taken) >> 20,
                        (f.used + f.reserve()).saturating_sub(f.target()) >> 20
                    )
                });
                format!(
                    "{} MB in use against a target of {} MB (a budget of {} MB, the reserve {} MB){heaps}",
                    f.used >> 20,
                    f.target() >> 20,
                    f.budget >> 20,
                    f.reserve() >> 20
                )
            });
            tracing::debug!(
                "kept mip textures per frame: changes answered from a shown texture {:.2}, from a kept one {:.2}, not \
                 found {:.2}; reads not made {:.2}, {:.2} MB; textures kept {:.2}, dropped for the limit {:.2} ({:.2} \
                 MB), kept ones replaced by a new texture of their name {:.2}, coarser kept ones retired for a finer \
                 set of their source {:.2}, new textures of a name shown elsewhere (not indexed) {:.2}; the check: \
                 pieces compared {:.1}, different {:.2} (expected 0), with nothing to compare {:.1}; now {kept} kept \
                 textures, {:.1} MB, {} shown; the card: {card}",
                c[FROM_SHOWN],
                c[FROM_KEPT],
                c[NOT_FOUND],
                c[READS_SAVED],
                mb(READ_BYTES_SAVED),
                c[KEPT_ENTERED],
                c[DROPPED],
                mb(DROPPED_BYTES),
                c[SUPERSEDED],
                c[COARSER_RETIRED],
                c[NOT_INDEXED],
                c[CHECK_COMPARED],
                c[CHECK_DIFFERENT],
                c[CHECK_UNCOMPARED],
                kept_bytes as f64 / 1e6,
                stored - kept,
            );
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = frames;
    // Said when a count moved since the line last said them: the counts
    // only rise, so their sum tells.
    static SAID: AtomicU64 = AtomicU64::new(0);
    let wrong: [u64; PREMISES] = std::array::from_fn(|i| WRONG[i].load(Relaxed));
    let sum: u64 = wrong.iter().sum();
    if sum != SAID.swap(sum, Relaxed) {
        let all: Vec<String> =
            wrong.iter().zip(PREMISE_NAMES).filter(|(n, _)| **n > 0).map(|(n, name)| format!("{name} {n}")).collect();
        tracing::warn!("mip handles: premises found wrong since the start (each said once): {}", all.join("; "));
    }
}

#[cfg(test)]
mod row_tests {
    use super::*;

    #[test]
    fn an_object_invalidates_saved_bytes_even_after_release() {
        let bytes = [42u8; 32];
        let handle = hand_out_loaded(&Loaded {
            texture: 0,
            desc: [0; 14],
            memory: bytes.as_ptr() as usize,
            size: bytes.len() as u64,
            row_prefix_len: bytes.len(),
        });
        field_names(handle, true);
        let held = memory_start(handle, bytes.len()).unwrap();
        // Simulate publication without requiring a D3D device.
        with_mips(|m| {
            let l = record(m, handle).unwrap().loaded.as_mut().unwrap();
            l.objects += 1;
            l.invalidate_rows();
        });
        let why = memory_start(handle, bytes.len()).unwrap_err();
        assert!(why.starts_with(PREMISE_NAMES[READ_OBJECT]), "{why}");
        object_gone(handle);
        let why = memory_start(handle, bytes.len()).unwrap_err();
        assert!(why.contains("no texture"), "{why}");
        field_names(handle, false);
        assert_eq!(&*held, &bytes);
    }

    #[test]
    fn an_unknown_handle_reports_its_address_and_reason() {
        let why = memory_start(0x1234, 64).expect_err("no handle");
        assert!(why.starts_with(PREMISE_NAMES[UNKNOWN]), "{why}");
        assert!(why.contains("0x1234"), "{why}");
        assert!(level_image(0x1234, 0).is_none());
    }
}

#[cfg(test)]
mod kept_limit_tests {
    use super::{compaction_pressure, kept_limit};

    #[test]
    fn heap_scans_require_pressure_or_an_explicit_override() {
        let target = 7000 << 20;
        assert_eq!(compaction_pressure(None, false), None);
        assert_eq!(compaction_pressure(None, true), Some(false));
        assert_eq!(compaction_pressure(Some((target - (256 << 20), target)), false), None);
        assert_eq!(compaction_pressure(Some((target - 1, target)), false), Some(false));
        assert_eq!(compaction_pressure(Some((target + 1, target)), false), Some(true));
        assert_eq!(compaction_pressure(Some((0, target)), true), Some(false));
    }

    #[test]
    fn the_mip_ceiling_scales_with_the_target_and_honours_explicit_limits() {
        assert_eq!(kept_limit(0, None), 128 << 20);
        assert_eq!(kept_limit(7680 << 20, None), 320 << 20);
        assert_eq!(kept_limit(u64::MAX, None), 512 << 20);
        assert_eq!(kept_limit(7680 << 20, Some(0)), 0);
        assert_eq!(kept_limit(7680 << 20, Some(1024 << 20)), 1024 << 20);
    }
}

#[cfg(test)]
mod precreate_tests {
    use super::parse_precreate_flag;

    #[test]
    fn mips_precreate_flag_defaults_on_and_respects_disable() {
        assert!(parse_precreate_flag(None));
        assert!(parse_precreate_flag(Some("1")));
        assert!(parse_precreate_flag(Some("true")));
        assert!(!parse_precreate_flag(Some("0")));
        assert!(!parse_precreate_flag(Some(" false ")));
        assert!(!parse_precreate_flag(Some("OFF")));
        assert!(!parse_precreate_flag(Some("no")));
    }
}

#[cfg(test)]
mod read_pool_tests {
    use super::{POOL_BYTES, POOL_CLASSES, Pool, class_of};

    #[test]
    fn a_read_takes_the_power_of_two_class_that_holds_it() {
        assert_eq!(class_of(1), Some((0, 4096)));
        assert_eq!(class_of(4096), Some((0, 4096)));
        assert_eq!(class_of(4097), Some((1, 8192)));
        assert_eq!(class_of(3 << 20), Some((10, 4 << 20)));
        assert_eq!(class_of(1 << (12 + POOL_CLASSES - 1)), Some((POOL_CLASSES - 1, 1 << (12 + POOL_CLASSES - 1))));
        assert_eq!(class_of((1 << (12 + POOL_CLASSES - 1)) + 1), None);
    }

    #[test]
    fn blocks_given_back_are_taken_again_by_their_class_up_to_the_cap() {
        let mut pool = Pool::new();
        assert_eq!(pool.take(3, 32 << 10), None);
        assert!(pool.give(3, 32 << 10, 0x1000));
        assert!(pool.give(3, 32 << 10, 0x2000));
        assert_eq!(pool.bytes, 64 << 10);
        // Another class has none.
        assert_eq!(pool.take(4, 64 << 10), None);
        assert_eq!(pool.take(3, 32 << 10), Some(0x2000));
        assert_eq!(pool.take(3, 32 << 10), Some(0x1000));
        assert_eq!(pool.take(3, 32 << 10), None);
        assert_eq!(pool.bytes, 0);
        // Past the cap, the caller frees the block.
        let big = POOL_BYTES / 2;
        assert!(pool.give(15, big, 0x10_0000));
        assert!(pool.give(15, big, 0x20_0000));
        assert!(!pool.give(0, 4096, 0x3000));
        assert_eq!(pool.bytes, POOL_BYTES);
    }

    /// A buffer's bytes outlive the map's reference while a request holds
    /// them, and go back to the pool only with the last.
    #[test]
    fn a_pooled_block_goes_back_with_its_last_reference() {
        let memory = super::Memory::for_read(10_000);
        assert_eq!(memory.len, 10_000);
        let held = memory.clone();
        drop(memory);
        // SAFETY: the held reference keeps the block; it is ours to write.
        unsafe { std::ptr::write_bytes(held.at, 0x5A, held.len) };
        drop(held);
        // A second buffer of the class works whether it reuses the block or not.
        let next = super::Memory::for_read(9_000);
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(next.at, 0, next.len) };
        assert!(next.cap >= next.len);
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    fn snapshot(ids: &[u64]) -> SparseHeaps {
        SparseHeaps {
            ids: ids.to_vec(),
            page: 0,
            revisions: vec![1; ids.len()],
            pressure: Pressure::default(),
        }
    }

    fn rank_of(ids: &[u64], heap: &u64) -> usize {
        ids.iter().position(|h| h == heap).unwrap()
    }

    #[test]
    fn a_blocked_prefix_does_not_hide_the_next_texture() {
        // Five sparse heaps, ranks 0..=4. The first four always refuse; the fifth places.
        let ids: Vec<u64> = (1..=5).collect();
        let sparse = snapshot(&ids);
        let mut history = Refusals::default();
        let mut relocate = |heap: &u64| {
            if *heap == 5 { Attempt::Placed(4096) } else { Attempt::Refused(Refusal::NoFit) }
        };
        // First look is allowed to stop at COMPACT_MOST_REFUSED (4 refusals).
        let first = history.place_limited(
            ids.clone(),
            &sparse,
            0,
            Limits::full(),
            |h| (*h, *h as usize),
            |h| rank_of(&ids, h),
            &mut relocate,
        );
        assert!(first.is_empty());
        // Second look must resume past the blocked prefix, not repeat heaps 1..=4.
        let second = history.place_limited(
            ids.clone(),
            &sparse,
            1,
            Limits::full(),
            |h| (*h, *h as usize),
            |h| rank_of(&ids, h),
            &mut relocate,
        );
        assert_eq!(second, vec![5]);
    }

    #[test]
    fn a_tail_longer_than_the_retry_window_is_still_visited() {
        // Vodka's `expired_heads_cannot_starve_a_tail_longer_than_the_retry_window`:
        // 41 candidates, all refusing: across 11 looks every candidate is visited.
        let ids: Vec<u64> = (1..=41).collect();
        let sparse = snapshot(&ids);
        let mut history = Refusals::default();
        let mut tried = Vec::new();
        for frame in 0..=10 {
            history.place_limited(
                ids.clone(),
                &sparse,
                frame,
                Limits::full(),
                |h| (*h, *h as usize),
                |h| rank_of(&ids, h),
                |h| {
                    tried.push(*h);
                    Attempt::Refused(Refusal::Rejected)
                },
            );
        }
        assert_eq!(&tried[..41], &ids[..]);
    }

    #[test]
    fn a_calm_card_moves_less_per_look_than_a_pressured_one() {
        let calm = Limits::for_pass(Pressure::default());
        assert_eq!((calm.max_textures, calm.max_bytes), (COMPACT_CALM_TEXTURES, COMPACT_CALM_BYTES));
        let pressed = Limits::for_pass(Pressure { over_target: true, ..Pressure::default() });
        assert_eq!((pressed.max_textures, pressed.max_bytes), (COMPACT_MOST_TEXTURES, COMPACT_MOST_BYTES));
    }

    #[test]
    fn a_pressure_change_reopens_every_refusal() {
        let ids = [1u64, 2];
        let mut sparse = snapshot(&ids);
        let mut history = Refusals::default();
        let probe = |history: &mut Refusals, sparse: &SparseHeaps, frame| {
            let mut tried = Vec::new();
            history.place_limited(
                ids.to_vec(),
                sparse,
                frame,
                Limits::full(),
                |h| (*h, *h as usize),
                |h| rank_of(&ids, h),
                |h| {
                    tried.push(*h);
                    Attempt::Refused(Refusal::NoFit)
                },
            );
            tried
        };
        assert_eq!(probe(&mut history, &sparse, 0), [1, 2]);
        // Both wait their retry window.
        assert!(probe(&mut history, &sparse, 1).is_empty());
        sparse.pressure.level += 1;
        assert_eq!(probe(&mut history, &sparse, 2), [1, 2]);
    }

    #[test]
    fn the_production_mapping_wires_the_shims_page_and_revisions() {
        let ids = vec![11u64, 12, 13];
        let pressure = Pressure::default();
        // A shim that reports only heap ids: page 0, revision 0 for each.
        let old = SparseHeaps::scanned(ids.clone(), None, pressure);
        assert_eq!(old.page, 0);
        assert_eq!(old.revisions, vec![0; 3], "the fallback is zeros");
        // A multi-page snapshot with pool revisions is wired through by rank.
        let new = SparseHeaps::scanned(ids, Some((2, vec![7, 8])), pressure);
        assert_eq!(new.page, 2);
        assert_eq!(new.revisions, vec![7, 8, 0], "a revision not reported falls back to 0");
    }

    #[test]
    fn a_multi_page_snapshot_resumes_on_its_own_page() {
        let ids: Vec<u64> = (1..=10).collect();
        let mut sparse = snapshot(&ids);
        sparse.page = 1;
        let mut history = Refusals::default();
        let mut tried = Vec::new();
        let mut look = |history: &mut Refusals, frame| {
            tried.clear();
            history.place_limited(
                ids.clone(),
                &sparse,
                frame,
                Limits::full(),
                |h| (*h, *h as usize),
                |h| rank_of(&ids, h),
                |h| {
                    tried.push(*h);
                    Attempt::Refused(Refusal::NoFit)
                },
            );
            tried.clone()
        };
        // Four refusals on page 1 leave its cursor after the fourth heap.
        assert_eq!(look(&mut history, 0), [1, 2, 3, 4]);
        assert_eq!(history.resume_after[0], None, "page 0's cursor is untouched");
        assert_eq!(history.resume_after[1], Some((4, 4)));
        // The next look on page 1 resumes past them rather than repeating them.
        assert_eq!(look(&mut history, 1), [5, 6, 7, 8]);
        assert_eq!(history.resume_after[1], Some((8, 8)));
    }

    #[test]
    fn a_refusal_waits_for_its_frame_or_a_new_revision() {
        let ids = [1u64, 2];
        let mut sparse = snapshot(&ids);
        let mut history = Refusals::default();
        let mut tried = Vec::new();
        let mut probe = |history: &mut Refusals, sparse: &SparseHeaps, frame| {
            tried.clear();
            history.place_limited(
                ids.to_vec(),
                sparse,
                frame,
                Limits::full(),
                |h| (*h, *h as usize),
                |h| rank_of(&ids, h),
                |h| {
                    tried.push(*h);
                    Attempt::Refused(Refusal::NoFit)
                },
            );
            tried.clone()
        };
        assert_eq!(probe(&mut history, &sparse, 0), [1, 2]);
        // Same revisions: both wait their retry window.
        assert!(probe(&mut history, &sparse, 1).is_empty());
        // A new revision of heap 1's pool reopens it alone, before its frame.
        sparse.revisions[0] += 1;
        assert_eq!(probe(&mut history, &sparse, 2), [1]);
        // The window over, heap 2 is tried again.
        assert_eq!(probe(&mut history, &sparse, 17), [2]);
    }
}

#[cfg(test)]
mod store_content_tests {
    use super::*;

    struct FakeState {
        bytes: Option<u64>,
        leaving: bool,
    }

    #[derive(Clone)]
    struct FakeTexture(Arc<FakeState>);

    impl FakeTexture {
        fn made(bytes: u64) -> Self {
            Self(Arc::new(FakeState { bytes: Some(bytes), leaving: false }))
        }

        fn unmade() -> Self {
            Self(Arc::new(FakeState { bytes: None, leaving: false }))
        }

        fn leaving(bytes: u64) -> Self {
            Self(Arc::new(FakeState { bytes: Some(bytes), leaving: true }))
        }
    }

    impl StoreTexture for FakeTexture {
        fn same(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }

        fn unmade(&self) -> bool {
            self.0.bytes.is_none()
        }

        fn bytes(&self) -> Option<u64> {
            self.0.bytes
        }

        fn leaving(&self) -> bool {
            self.0.leaving
        }
    }

    fn name(path: u32, index: u32, first: u32) -> Name {
        Name { path, index, first }
    }

    /// The content index is exactly the one `by_name`'s keys give, and the
    /// kept side agrees with the entries it names.
    fn assert_consistent(store: &Store<FakeTexture>) {
        let sorted = |index: &ContentIndex| {
            let mut sources: Vec<_> = index
                .0
                .iter()
                .map(|(&source, levels)| {
                    let mut levels = levels.clone();
                    levels.sort_unstable();
                    (source, levels)
                })
                .collect();
            sources.sort_unstable();
            sources
        };
        let mut rebuilt = ContentIndex::default();
        for &name in store.by_name.keys() {
            rebuilt.insert(name);
        }
        assert_eq!(sorted(&store.by_content), sorted(&rebuilt));
        let mut bytes = 0;
        for (&since, name) in &store.kept {
            let stored = &store.by_name[name];
            assert_eq!((stored.users, stored.since), (0, since), "{name:?}");
            bytes += stored.bytes;
        }
        assert_eq!(store.kept_bytes, bytes);
    }

    #[test]
    fn content_index_tracks_variants_and_removes_empty_sources() {
        let mut index = ContentIndex::default();
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        index.insert(coarse);
        index.insert(coarse);
        index.insert(fine);

        assert!(index.has_finer(coarse));
        assert!(!index.has_finer(fine));
        assert_eq!(index.0.get(&(3, 7)).unwrap(), &[6, 2]);

        index.remove(fine);
        assert!(!index.has_finer(coarse));
        index.remove(coarse);
        assert!(!index.0.contains_key(&(3, 7)));
    }

    #[test]
    fn content_index_tracks_finer_and_coarser_levels_and_cleans_up() {
        let mut idx = ContentIndex::default();
        let mip0 = name(10, 20, 0);
        let mip2 = name(10, 20, 2);
        let mip4 = name(10, 20, 4);
        let other = name(10, 21, 0);

        idx.insert(mip2);
        idx.insert(mip2); // idempotent
        idx.insert(mip4);
        idx.insert(other);

        assert!(!idx.has_finer(mip2));
        assert!(idx.has_finer(mip4));
        assert!(!idx.has_finer(other));

        idx.insert(mip0);
        assert!(idx.has_finer(mip2));
        assert!(idx.has_finer(mip4));
        let mut coarser: Vec<_> =
            idx.0.get(&(mip0.path, mip0.index)).unwrap().iter().copied().filter(|&first| first > mip0.first).collect();
        coarser.sort_unstable();
        assert_eq!(coarser, vec![2, 4]);

        idx.remove(mip0);
        assert!(!idx.has_finer(mip2));
        idx.remove(mip2);
        idx.remove(mip4);
        assert!(!idx.0.contains_key(&(10, 20)));
        assert!(idx.0.contains_key(&(10, 21)));
    }

    #[test]
    fn short_of_room_only_when_the_kept_side_is_at_its_ceiling() {
        let mut store = Store::<FakeTexture> { limit: 100, ..Store::default() };
        assert!(!store.short_of_room(100));
        assert!(store.short_of_room(101));
        store.kept_bytes = 60;
        assert!(!store.short_of_room(40));
        assert!(store.short_of_room(41));
        store.limit = 0;
        assert!(store.short_of_room(0));
    }

    fn enter(store: &mut Store<FakeTexture>, name: Name, texture: &FakeTexture, frame: u64) {
        enter_with_key(store, name, [0; 14], texture, frame);
    }

    fn enter_with_key(store: &mut Store<FakeTexture>, name: Name, key: [u32; 14], texture: &FakeTexture, frame: u64) {
        assert!(store.enter_at(name, key, texture, None, frame));
        assert_consistent(store);
    }

    fn release(store: &mut Store<FakeTexture>, name: Name, texture: &FakeTexture, frame: u64) {
        store.release_at(name, texture, frame, |_| {});
        assert_consistent(store);
    }

    /// A store with room to spare: nothing makes a coarser set go.
    fn roomy() -> Store<FakeTexture> {
        Store { limit: u64::MAX, ..Store::default() }
    }

    fn keep(store: &mut Store<FakeTexture>, name: Name, texture: &FakeTexture, frame: u64) {
        enter(store, name, texture, frame);
        release(store, name, texture, frame);
    }

    #[test]
    fn entering_finer_drops_only_coarser_kept_variants() {
        let mut store = Store::<FakeTexture>::default();
        let coarse_kept = name(3, 7, 6);
        let coarse_live = name(3, 7, 8);
        let fine = name(3, 7, 2);
        let coarse_kept_texture = FakeTexture::made(64);
        let coarse_live_texture = FakeTexture::made(96);
        let fine_texture = FakeTexture::made(128);

        keep(&mut store, coarse_kept, &coarse_kept_texture, 10);
        enter(&mut store, coarse_live, &coarse_live_texture, 11);
        assert_eq!(store.kept_bytes, 64);

        enter(&mut store, fine, &fine_texture, 12);

        assert!(!store.by_name.contains_key(&coarse_kept));
        assert!(store.by_name.contains_key(&coarse_live));
        assert!(store.by_name.contains_key(&fine));
        assert_eq!(store.kept_bytes, 0);
        assert!(store.kept.is_empty());
        assert_eq!(store.going.back().map(|&(_, frame, bytes)| (frame, bytes)), Some((12, 64)));
        assert!(store.by_content.has_finer(coarse_live));
        assert!(!store.by_content.has_finer(fine));
    }

    #[test]
    fn releasing_coarser_after_finer_exists_never_keeps_it() {
        let mut store = Store::<FakeTexture>::default();
        let fine = name(3, 7, 2);
        let coarse = name(3, 7, 6);
        let fine_texture = FakeTexture::made(128);
        let coarse_texture = FakeTexture::made(64);

        keep(&mut store, fine, &fine_texture, 20);
        enter(&mut store, coarse, &coarse_texture, 21);
        release(&mut store, coarse, &coarse_texture, 22);

        assert!(!store.by_name.contains_key(&coarse));
        assert_eq!(store.kept_bytes, 128);
        assert_eq!(store.kept.len(), 1);
        assert_eq!(store.going.back().map(|&(_, frame, bytes)| (frame, bytes)), Some((22, 64)));
        assert!(store.by_content.has_finer(coarse));
        assert_eq!(store.by_content.0.get(&(3, 7)).unwrap().as_slice(), &[2]);
    }

    #[test]
    fn superseding_leaving_coarser_does_not_double_count_retirement() {
        let mut store = Store::<FakeTexture>::default();
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let coarse_texture = FakeTexture::leaving(64);
        let fine_texture = FakeTexture::made(128);

        keep(&mut store, coarse, &coarse_texture, 30);
        enter(&mut store, fine, &fine_texture, 31);

        assert!(!store.by_name.contains_key(&coarse));
        assert_eq!(store.kept_bytes, 0);
        assert!(store.going.is_empty());
    }

    #[test]
    fn with_room_to_spare_a_coarse_first_restream_finds_the_kept_coarse_set() {
        let mut store = roomy();
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let coarse_texture = FakeTexture::made(64);
        let fine_texture = FakeTexture::made(1024);

        keep(&mut store, coarse, &coarse_texture, 10);
        // The handle moves to the finer set, then lets it go.
        keep(&mut store, fine, &fine_texture, 11);

        assert_eq!(store.kept.len(), 2);
        assert_eq!(store.kept_bytes, 64 + 1024);
        // Streamed in again coarse first: a kept hit, as on main.
        assert!(store.find(coarse, &[0; 14], 0).is_some_and(|(t, _)| t.same(&coarse_texture)));
        assert_consistent(&store);
        // The coarser set let go again with the finer one kept: kept too.
        release(&mut store, coarse, &coarse_texture, 12);
        assert_eq!(store.kept.len(), 2);
    }

    #[test]
    fn an_unmade_finer_set_retires_no_coarser_one() {
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let coarse_texture = FakeTexture::made(64);
        let fine_texture = FakeTexture::unmade();

        // Finer entered after the coarser one was kept.
        let mut store = Store::<FakeTexture>::default();
        keep(&mut store, coarse, &coarse_texture, 10);
        enter(&mut store, fine, &fine_texture, 11);
        assert!(store.by_name.contains_key(&coarse));
        release(&mut store, fine, &fine_texture, 12);
        assert!(!store.by_name.contains_key(&fine));
        assert!(store.find(coarse, &[0; 14], 0).is_some());

        // Coarser let go while the unmade finer one is shown.
        let mut store = Store::<FakeTexture>::default();
        enter(&mut store, fine, &fine_texture, 20);
        keep(&mut store, coarse, &coarse_texture, 21);
        assert_eq!(store.kept_bytes, 64);
        release(&mut store, fine, &fine_texture, 22);
        assert!(store.find(coarse, &[0; 14], 0).is_some());
    }

    #[test]
    fn a_finer_set_of_another_description_retires_no_coarser_one() {
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let coarse_texture = FakeTexture::made(64);
        let fine_texture = FakeTexture::made(1024);

        // Finer entered (and kept) after the coarser one was kept.
        let mut store = Store::<FakeTexture>::default();
        keep(&mut store, coarse, &coarse_texture, 10);
        enter_with_key(&mut store, fine, [1; 14], &fine_texture, 11);
        assert!(store.by_name.contains_key(&coarse));
        release(&mut store, fine, &fine_texture, 12);
        assert_eq!(store.kept.len(), 2);

        // Coarser let go while the finer one of another description is shown.
        let mut store = Store::<FakeTexture>::default();
        enter_with_key(&mut store, fine, [1; 14], &fine_texture, 20);
        keep(&mut store, coarse, &coarse_texture, 21);
        assert_eq!(store.kept_bytes, 64);
        assert!(store.find(coarse, &[0; 14], 0).is_some());
    }

    #[test]
    fn a_kept_set_shown_again_and_let_go_is_kept_again_beside_its_siblings() {
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let coarse_texture = FakeTexture::made(64);
        let fine_texture = FakeTexture::made(1024);

        let mut store = roomy();
        keep(&mut store, coarse, &coarse_texture, 10);
        keep(&mut store, fine, &fine_texture, 11);
        let (found, _) = store.find(fine, &[0; 14], 0).expect("kept");
        assert_consistent(&store);
        assert_eq!(store.kept.len(), 1);
        release(&mut store, fine, &found, 12);
        assert_eq!(store.kept.len(), 2);
        assert_eq!(store.by_content.0.get(&(3, 7)).map(Vec::len), Some(2));

        // Short of room: kept again, and the coarser sibling makes way.
        let mut store = roomy();
        keep(&mut store, coarse, &coarse_texture, 20);
        keep(&mut store, fine, &fine_texture, 21);
        let (found, _) = store.find(fine, &[0; 14], 0).expect("kept");
        store.limit = 0;
        release(&mut store, fine, &found, 22);
        assert!(!store.by_name.contains_key(&coarse));
        assert_eq!(store.by_content.0.get(&(3, 7)).unwrap(), &[2]);
    }

    #[test]
    fn entries_route_through_the_content_index() {
        let mut store = Store::<FakeTexture>::default();
        let coarse = name(3, 7, 6);
        let fine = name(3, 7, 2);
        let texture = FakeTexture::made(10);
        assert!(texture.same(&texture.clone()));
        assert!(!texture.same(&FakeTexture::made(10)), "distinct textures are not the same");
        assert!(!texture.leaving());
        let entry = |hosted: FakeTexture| Stored { hosted, key: [0; 14], users: 1, since: 0, bytes: 0, hashes: None };
        store.insert_entry(coarse, entry(texture));
        store.insert_entry(fine, entry(FakeTexture::made(4)));
        assert_consistent(&store);
        assert_eq!(store.by_content.0[&(3, 7)], [6, 2]);
        assert!(store.by_content.has_finer(coarse));
        // Removing the finer variant leaves the source; removing the last removes it.
        store.remove_entry(fine);
        assert_consistent(&store);
        assert!(!store.by_content.has_finer(coarse));
        assert!(store.remove_entry(coarse).is_some());
        assert_consistent(&store);
        assert!(store.by_content.0.is_empty());
        // An unmade texture is an entry like any other until it is removed.
        store.insert_entry(name(4, 1, 0), entry(FakeTexture::unmade()));
        assert_consistent(&store);
        assert!(store.remove_entry(name(4, 1, 0)).is_some_and(|s| s.hosted.unmade()));
        assert_consistent(&store);
    }

    /// Upstream `576de5a` `replacing_same_name_defers_old_texture_without_
    /// duplicate_index_entry`, adapted: the replaced texture drops in place
    /// (no `deferred`), so only the index and the shown texture are asserted.
    #[test]
    fn replacing_same_name_keeps_one_index_entry_and_shows_the_new_texture() {
        let mut store = Store::<FakeTexture>::default();
        let texture_name = name(3, 7, 6);
        let old_texture = FakeTexture::made(64);
        let new_texture = FakeTexture::made(96);

        keep(&mut store, texture_name, &old_texture, 40);
        enter(&mut store, texture_name, &new_texture, 41);

        assert_eq!(store.kept_bytes, 0);
        assert_eq!(store.by_content.0.get(&(3, 7)).unwrap(), &[6]);
        assert!(store.by_name.get(&texture_name).unwrap().hosted.same(&new_texture));
    }

    /// Upstream `576de5a` `budget_eviction_removes_the_source_from_content_
    /// index`, adapted: `drop_oldest` takes only the frame here.
    #[test]
    fn budget_eviction_removes_the_source_from_content_index() {
        let mut store = Store::<FakeTexture>::default();
        let texture_name = name(3, 7, 6);
        let texture = FakeTexture::made(64);
        keep(&mut store, texture_name, &texture, 50);

        assert_eq!(store.drop_oldest(51), Some(64));

        assert!(!store.by_content.0.contains_key(&(3, 7)));
        assert_eq!(store.kept_bytes, 0);
    }

    /// Upstream `576de5a` `release_ignores_a_different_texture_handle`,
    /// adapted: no `deferred` to assert empty.
    #[test]
    fn release_ignores_a_different_texture_handle() {
        let mut store = Store::<FakeTexture>::default();
        let texture_name = name(3, 7, 6);
        let active = FakeTexture::made(64);
        let other = FakeTexture::made(64);

        enter(&mut store, texture_name, &active, 60);
        release(&mut store, texture_name, &other, 61);

        assert_eq!(store.by_name.get(&texture_name).unwrap().users, 1);
        assert_eq!(store.kept_bytes, 0);
    }

    /// Upstream `576de5a` `unmade_texture_is_not_found_and_release_removes_
    /// its_index`, adapted: no `deferred` to assert.
    #[test]
    fn unmade_texture_is_not_found_and_release_removes_its_index() {
        let mut store = Store::<FakeTexture>::default();
        let texture_name = name(3, 7, 6);
        let unmade = FakeTexture::unmade();

        enter(&mut store, texture_name, &unmade, 70);
        assert!(store.find(texture_name, &[0; 14], 0).is_none());
        release(&mut store, texture_name, &unmade, 71);

        assert!(!store.by_name.contains_key(&texture_name));
        assert!(!store.by_content.0.contains_key(&(3, 7)));
    }

    /// A texture whose registry entry already left is not free space the
    /// system counts yet: its drop adds nothing to `going` (its bytes were
    /// credited when it left). Upstream guards every drop so; `drop_named`
    /// did not.
    #[test]
    fn a_leaving_drop_is_not_credited_as_free_space_again() {
        let texture_name = name(3, 7, 6);
        let mut store = Store::<FakeTexture>::default();
        let leaving = FakeTexture::leaving(64);
        keep(&mut store, texture_name, &leaving, 40);

        assert_eq!(store.drop_oldest(41), Some(64));
        assert!(store.going.is_empty(), "a leaving texture's bytes are not counted free again");

        // A made texture's drop is credited, as before.
        let mut store = Store::<FakeTexture>::default();
        let made = FakeTexture::made(64);
        keep(&mut store, texture_name, &made, 42);
        assert_eq!(store.drop_oldest(43), Some(64));
        assert_eq!(store.going.back().map(|&(_, frame, bytes)| (frame, bytes)), Some((43, 64)));
    }

    /// The look caches the ceiling even with nothing kept (upstream does this
    /// so a later release need not query the card on a worker). `trim`
    /// returned early while empty, leaving `limit` at 0: the next release
    /// then dropped a coarser set beside a finer one although the card had
    /// room.
    #[test]
    fn a_look_with_nothing_kept_still_caches_the_ceiling() {
        let mut store = Store::<FakeTexture>::default();
        let figures =
            || Some(crate::cardmem::Figures { budget: 8 << 30, system: 8 << 30, used: 0 });
        store.trim_with(1, figures, || 0, || None);
        assert!(store.limit > 0, "the ceiling is cached with nothing kept");

        let fine = name(3, 7, 2);
        let coarse = name(3, 7, 6);
        let fine_texture = FakeTexture::made(128);
        let coarse_texture = FakeTexture::made(64);
        keep(&mut store, fine, &fine_texture, 2);
        enter(&mut store, coarse, &coarse_texture, 3);
        release(&mut store, coarse, &coarse_texture, 4);

        assert!(store.by_name.contains_key(&coarse), "kept: the cached ceiling had room");
        assert_eq!(store.kept.len(), 2);
    }

    /// A seeded mix of enters, releases, finds and drops (the oldest, as a
    /// trim does, and any kept one, as `compact` does through `drop_kept`)
    /// over a few sources and first levels, made and unmade, two
    /// descriptions, with and without room: the index stays exact.
    #[test]
    fn random_operations_keep_the_index_in_step_with_the_store() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for limit in [0, 4096, u64::MAX] {
            let mut store = Store::<FakeTexture> { limit, ..Store::default() };
            let mut shown: Vec<(Name, FakeTexture)> = Vec::new();
            for frame in 0..3000u64 {
                let n = name(next(3) as u32, 0, next(5) as u32);
                let key = [next(2) as u32; 14];
                match next(6) {
                    0 | 1 => {
                        let texture = if next(6) == 0 {
                            FakeTexture::unmade()
                        } else {
                            FakeTexture::made(1 + next(512) as u64)
                        };
                        if store.enter_at(n, key, &texture, None, frame) {
                            shown.push((n, texture));
                        }
                    }
                    2 if !shown.is_empty() => {
                        let (n, texture) = shown.swap_remove(next(shown.len()));
                        store.release_at(n, &texture, frame, |_| {});
                    }
                    3 => {
                        if let Some((texture, _)) = store.find(n, &key, 0) {
                            shown.push((n, texture));
                        }
                    }
                    4 => {
                        store.drop_oldest(frame);
                    }
                    _ if !store.kept.is_empty() => {
                        let since = *store.kept.keys().nth(next(store.kept.len())).unwrap();
                        let kept = store.kept.remove(&since).unwrap();
                        assert!(store.drop_named(frame, kept).is_some());
                    }
                    _ => {}
                }
                assert_consistent(&store);
                store.going.clear();
            }
        }
    }

    fn seed_store(unrelated: u32, variants: u32) -> Store<FakeTexture> {
        let mut store = Store::<FakeTexture>::default();
        let mut since = 0u64;
        let mut seed = |store: &mut Store<FakeTexture>, name: Name| {
            since += 1;
            store.insert_entry(
                name,
                Stored { hosted: FakeTexture::made(1), key: [0; 14], users: 0, since, bytes: 1, hashes: None },
            );
            store.kept.insert(since, name);
            store.kept_bytes += 1;
        };
        for path in 1000..(1000 + unrelated) {
            seed(&mut store, name(path, 0, 0));
        }
        for first in 1..=variants {
            seed(&mut store, name(1, 0, first));
        }
        // The target both drops below are given. Upstream's benchmark omits
        // it, so its indexed path returns at once and its assertions on
        // `deferred` could never hold (it is `#[ignore]`d there).
        seed(&mut store, name(1, 0, 0));
        store
    }

    // Equivalent linear lookup baseline: scan every stored texture, collect
    // matching coarser variants, then retire them and update the source index.
    // Test-only: the store has no coarser-variant retirement on its own, so
    // the benchmark below compares two implementations of the policy.
    fn drop_coarser_scan(store: &mut Store<FakeTexture>, name: Name, frame: u64) {
        let candidates: Vec<_> = store
            .by_name
            .iter()
            .filter_map(|(&candidate, stored)| {
                (candidate.path == name.path
                    && candidate.index == name.index
                    && candidate.first > name.first
                    && stored.users == 0)
                    .then_some(candidate)
            })
            .collect();
        for candidate in candidates {
            if let Some(removed) = store.by_name.remove(&candidate) {
                store.kept.remove(&removed.since);
                store.kept_bytes = store.kept_bytes.saturating_sub(removed.bytes);
                if !removed.hosted.leaving() {
                    store.going.push_back((crate::host::started(), frame, removed.bytes));
                }
                add(SUPERSEDED, 1);
            }
        }
        store.by_content.0.remove(&(name.path, name.index));
    }

    /// Microbenchmark only; run with `cargo test --release -p larp-gpu --lib mips::store_content_tests::indexed_drop_scales_with_variant_count_not_total_store_size -- --ignored --nocapture`.
    #[test]
    #[ignore = "microbenchmark; not a timing-sensitive CI test"]
    fn indexed_drop_scales_with_variant_count_not_total_store_size() {
        use std::time::{Duration, Instant};

        fn median(samples: &mut [Duration]) -> Duration {
            samples.sort_unstable();
            samples[samples.len() / 2]
        }

        const UNRELATED: u32 = 10_000;
        const VARIANTS: u32 = 16;
        const RUNS: usize = 7;
        let target = name(1, 0, 0);
        let mut scan_samples = Vec::with_capacity(RUNS);
        let mut indexed_samples = Vec::with_capacity(RUNS);

        for _ in 0..RUNS {
            let mut store = seed_store(UNRELATED, VARIANTS);
            let start = Instant::now();
            drop_coarser_scan(&mut store, target, 100);
            scan_samples.push(start.elapsed());
            assert_eq!(store.kept_bytes, u64::from(UNRELATED) + 1);
            assert_eq!(store.by_name.len(), UNRELATED as usize + 1);
            assert_eq!(store.going.len(), VARIANTS as usize);
            assert!(!store.by_content.0.contains_key(&(1, 0)));

            let mut store = seed_store(UNRELATED, VARIANTS);
            let start = Instant::now();
            store.drop_coarser_kept(target, 100);
            indexed_samples.push(start.elapsed());
            assert_eq!(store.kept_bytes, u64::from(UNRELATED) + 1);
            assert_eq!(store.by_name.len(), UNRELATED as usize + 1);
            assert_eq!(store.going.len(), VARIANTS as usize);
            // The target itself stays: only coarser levels of its source go.
            assert_eq!(store.by_content.0.get(&(1, 0)).map(Vec::as_slice), Some(&[0][..]));
        }

        let scan = median(&mut scan_samples);
        let indexed = median(&mut indexed_samples);
        eprintln!(
            "coarser mip drop: linear scan {scan:?}, indexed in-place {indexed:?}, speedup {:.2}x ({UNRELATED} unrelated entries, {VARIANTS} variants, {RUNS} runs)",
            scan.as_secs_f64() / indexed.as_secs_f64(),
        );
    }

    /// The counter is appended after ours (index 55, `COUNTS` 56): upstream's
    /// index 44 is `EARLY_MADE` here (the port plan, section 4.6). Reads it, so
    /// a counter added without its room - or upstream's number copied - fails.
    #[test]
    fn the_coarser_retired_counter_has_room_after_the_last_one() {
        assert_eq!(COARSER_RETIRED, LANDING_US + 1);
        assert_eq!(COUNTS, COARSER_RETIRED + 1);
        // Compiles and reads only if `FRAME` is sized past it.
        assert_eq!(FRAME.len(), COUNTS);
        let _ = FRAME[COARSER_RETIRED].load(Relaxed);
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    /// RGBA8, seven mip levels, SW_64KB_S, `slices` slices, showing from
    /// `first`.
    fn texture(slices: u32, first: u32) -> Record {
        let key = [3, 0, 0, 0, 64, 0, 64, (7 << 16) | slices, 28, 1, 0, 0x109, 0, 0];
        let layout = crate::resource::placed_layout(&key).unwrap();
        Record {
            range: Range {
                kind: Kind::InPlace,
                texinfo: 0,
                class: 0,
                desc: key,
                first,
                size: layout.size,
                cpu_read: false,
                shifted: false,
                content: Some(Content { path: 3, index: 2 }),
            },
            key,
            shown: None,
            shown_name: None,
            shown_whole: false,
            shown_hashes: None,
            target: first,
            changes: VecDeque::new(),
            next_change: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: None,
        }
    }

    fn change(shape: Arc<Shape>, new: (u32, u32)) -> Change {
        Change {
            id: 0,
            first: new.0,
            new,
            shape: Some(shape),
            hosted: None,
            open: 0,
            issued: false,
            done: BTreeSet::new(),
            name: None,
            found: false,
            found_hashes: None,
            hashes: Hashes::new(),
        }
    }

    #[test]
    fn a_full_in_place_read_widens_the_level_set_once_its_pieces_are_in() {
        for slices in [1, 2] {
            let r = texture(slices, 2);
            let levels = levels_of(&r);
            assert!(levels > 2);
            let shape = crate::texevents::handle_shape(&r.key, 0).unwrap();
            let bytes = shape.layout().size as usize;

            // A growth of a handle showing from level 2: levels 0..2 are read
            // until a whole in-place read replaces the set.
            let delta = level_delta(&r, 0);
            assert_eq!(delta, (0, 2));
            let mut c = change(shape.clone(), delta);

            // A read that does not hold the whole image keeps the delta.
            assert_eq!(read_levels(&r, &c, &shape, 0, bytes - 1), delta);
            // A whole, unshifted 2D read may replace every missing level.
            let new = read_levels(&r, &c, &shape, 0, bytes);
            assert_eq!(new, (0, levels));

            let mut pieces: Vec<_> = (0..levels).flat_map(|l| (0..slices).map(move |s| (l, s))).collect();
            let last = pieces.pop().unwrap();
            record_pieces(&mut c, new, slices, pieces);
            assert_eq!(c.new, delta, "widened before its last piece landed");
            record_pieces(&mut c, new, slices, vec![last]);
            assert_eq!(c.new, new);
            assert_eq!(missing_pieces(&c.done, new, slices), 0);
        }
    }

    #[test]
    fn only_a_whole_unshifted_in_place_2d_read_of_a_growth_widens() {
        let mut r = texture(2, 2);
        let levels = levels_of(&r);
        let shape = crate::texevents::handle_shape(&r.key, 0).unwrap();
        let bytes = shape.layout().size as usize;
        let delta = level_delta(&r, 0);
        let c = change(shape.clone(), delta);

        // Not a read of the whole image.
        assert_eq!(read_levels(&r, &c, &shape, 1, bytes), delta);
        // A shifted range's bytes are not the full description's image.
        r.range.shifted = true;
        assert_eq!(read_levels(&r, &c, &shape, 0, bytes), delta);
        r.range.shifted = false;
        // A texture found in the store reads for the check alone.
        let mut found = change(shape.clone(), delta);
        found.found = true;
        assert_eq!(read_levels(&r, &found, &shape, 0, bytes), delta);
        // A volume's read is not the 2D replacement.
        let mut volume = r;
        volume.key[0] = D3D12_RESOURCE_DIMENSION_TEXTURE3D.0 as u32;
        let volume_shape = crate::texevents::handle_shape(&volume.key, 0).unwrap();
        assert_eq!(volume_shape.layout().desc.dimension, larp_formats::texture::Dimension::Tex3d);
        assert_eq!(read_levels(&volume, &c, &volume_shape, 0, volume_shape.layout().size as usize), delta);
        assert_eq!(levels, levels_of(&volume));
    }

    #[test]
    fn a_volume_read_must_supply_the_whole_suffix() {
        let mut r = texture(1, 2);
        r.key[0] = D3D12_RESOURCE_DIMENSION_TEXTURE3D.0 as u32;
        let levels = levels_of(&r);
        assert!(levels > 2, "the 3D description is not understood");
        // A failed or queued change could leave a gap below the target: the
        // volume read supplies every level.
        assert_eq!(level_delta(&r, 0), (0, levels));
        // A 2D texture keeps the normal delta.
        let flat = texture(1, 2);
        assert_eq!(level_delta(&flat, 1), (1, 2));
    }
}
