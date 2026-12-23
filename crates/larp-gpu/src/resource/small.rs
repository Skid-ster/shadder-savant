//! Place small read-only 2D textures on disjoint portions of 64 KiB heaps.
//! Offsets advance monotonically, so no two textures ever share a byte: a
//! descriptor or an in-flight list that outlives its title texture still
//! reaches only its own range.
//!
//! A committed small texture is a 64 KiB allocation of its own: D3D12 places
//! a texture on the default alignment, so a 16 KiB BC texture takes as much
//! as a 64 KiB one, and the title makes thousands of them. Here they take
//! pieces of one 64 KiB heap instead, four 16 KiB textures to a heap.
//!
//! Ported from Victory Bogdy's `runtime/crates/victory-gpu/src/resource/small.rs`
//! (its `place`/`candidate` and the heap-backed `BACKING_HEAP` private data).
//! Default off (`LARP_SMALL_TEXTURES=1` turns it on): the committed path
//! remains the default. The heaps are counted once each in `crate::hostmem`'s
//! texture pool; a texture's piece is never reused, even after it is gone
//! (as upstream: a failed or released range is never handed out again).

use std::collections::HashMap;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, Interface};

const PAGE: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
const ALIGN: u64 = D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT as u64;
/// The heap a small texture lies in, kept alive for every reference that can
/// still name the texture (descriptors, in-flight lists) through its private
/// data.
const BACKING_HEAP: GUID = GUID::from_u128(0x23d43667_69e5_419c_91c1_93111c29e7ac);

/// Whether small read-only textures are packed into shared 64 KiB heaps
/// (`LARP_SMALL_TEXTURES`, default off: only `1`/`on`/`true`/`yes` turns it on).
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("LARP_SMALL_TEXTURES")
            .and_then(|v| v.to_str().map(|v| v.trim().to_ascii_lowercase()))
            .is_some_and(|v| matches!(v.as_str(), "1" | "on" | "true" | "yes"));
        tracing::info!(on, "host texture: small read-only textures packed into shared 64 KiB heaps (LARP_SMALL_TEXTURES)");
        on
    })
}

/// The pools of 64 KiB heaps, by device.
static POOLS: Mutex<std::collections::BTreeMap<usize, Pool>> = Mutex::new(std::collections::BTreeMap::new());

#[derive(Default)]
struct Pool {
    /// The heap pieces are cut from now, and the bytes of it used.
    current: Option<(ID3D12Heap, u64)>,
    // Layout is native-device-specific. Cache only the common shapes.
    sizes: HashMap<(i32, u64, u32, u16), Option<u64>>,
}

/// Only single-plane color and BC textures. A 4 KiB tile contains the given
/// number of blocks, and the most detailed mip may span at most 16 such tiles.
fn candidate(d: &D3D12_RESOURCE_DESC) -> bool {
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.Flags != D3D12_RESOURCE_FLAG_NONE
        || d.Layout != D3D12_TEXTURE_LAYOUT_UNKNOWN
        || d.DepthOrArraySize != 1
        || d.SampleDesc.Count != 1
        || d.SampleDesc.Quality != 0
        || d.Alignment != 0
    {
        return false;
    }
    let (tile_width, tile_height) = match d.Format.0 {
        1..=4 => (16, 16),                                      // 128-bit color
        9..=18 => (32, 16),                                     // 64-bit color
        23..=32 | 34..=38 | 41..=43 | 67 | 87..=93 => (32, 32), // 32-bit color
        48..=54 | 56..=59 => (64, 32),                          // 16-bit color
        60..=65 => (64, 64),                                    // 8-bit color
        70..=72 | 79..=81 => (128, 64),                         // 8-byte BC blocks
        73..=78 | 82..=84 | 94..=99 => (64, 64),                // 16-byte BC blocks
        _ => return false,
    };
    d.Width > 0
        && d.Height > 0
        && d.Width.div_ceil(tile_width) <= 16 / u64::from(d.Height.div_ceil(tile_height))
}

/// Whether a piece of `size` bytes fits in the current 64 KiB heap after
/// `used` bytes (`None`: there is no heap). The packing arithmetic, apart from
/// the device.
fn room(current: Option<u64>, size: u64) -> Option<u64> {
    match current {
        Some(used) if used + size <= PAGE => Some(used),
        _ => None,
    }
}

/// A read-only texture of `desc` (the host's layout) in `state`, placed on a
/// piece of a shared 64 KiB heap; `None` where it is not eligible, the switch
/// is off, or the host refuses.
pub(super) fn place(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !enabled() || !candidate(desc) {
        return None;
    }
    // The small alignment is what lets several textures lie in one heap.
    let d = D3D12_RESOURCE_DESC { Alignment: ALIGN, ..*desc };
    let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
    let pool = pools.entry(device.as_raw() as usize).or_default();
    let shape = (d.Format.0, d.Width, d.Height, d.MipLevels);
    let size = match pool.sizes.get(&shape) {
        Some(size) => *size,
        None => {
            // SAFETY: query the complete native description, including every mip.
            let allocation = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
            let size = (allocation.Alignment == ALIGN
                && (ALIGN..PAGE).contains(&allocation.SizeInBytes)
                && allocation.SizeInBytes.is_multiple_of(ALIGN))
            .then_some(allocation.SizeInBytes);
            if pool.sizes.len() < 256 {
                pool.sizes.insert(shape, size);
            }
            size
        }
    }?;
    if room(pool.current.as_ref().map(|(_, used)| *used), size).is_none() {
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: PAGE,
            Alignment: PAGE,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: a standard aligned default heap and a typed out pointer.
        unsafe { device.CreateHeap(&heap_desc, &mut heap).ok()? };
        let heap = heap?;
        crate::hostmem::heap(crate::hostmem::Pool::Textures, &heap);
        pool.current = Some((heap, 0));
    }
    let (heap, offset) = {
        let (heap, used) = pool.current.as_mut()?;
        let offset = *used;
        *used += size;
        (heap.clone(), offset)
    };
    if offset + size == PAGE {
        pool.current = None;
    }
    // Reserve before releasing the lock. Native creation on different title
    // threads can proceed independently; a failed range is never reused.
    drop(pools);
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: this range is aligned, fits this heap, and has never been used.
    unsafe { device.CreatePlacedResource(&heap, offset, &d, state, None, &mut texture).ok()? };
    let texture = texture?;
    // Also retain the heap for independent COM references in descriptors and
    // in-flight command lists, through final release of the native texture.
    // SAFETY: a plain call on live objects; the host takes its own reference
    // to the heap and releases it when it destroys the texture.
    unsafe { texture.SetPrivateDataInterface(&BACKING_HEAP, &heap).ok()? };
    Some(texture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn desc(size: (u64, u32), format: DXGI_FORMAT, mips: u16) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: size.0,
            Height: size.1,
            DepthOrArraySize: 1,
            MipLevels: mips,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    #[test]
    fn small_texture_eligibility_excludes_writable_large_and_multisample_resources() {
        let d = desc((128, 128), DXGI_FORMAT_BC7_UNORM, 8);
        assert!(candidate(&d));
        for invalid in [
            D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..d },
            D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..d },
            D3D12_RESOURCE_DESC { DepthOrArraySize: 2, ..d },
            D3D12_RESOURCE_DESC { SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 }, ..d },
            D3D12_RESOURCE_DESC { Width: 1025, Height: 65, ..d },
            D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_NV12, ..d },
            D3D12_RESOURCE_DESC { Height: 0, ..d },
        ] {
            assert!(!candidate(&invalid));
        }
    }

    #[test]
    fn small_textures_share_a_heap_until_it_is_full() {
        // 16 KiB pieces: four in one 64 KiB heap, the fifth does not fit.
        let mut used = Some(0);
        for _ in 0..4 {
            let at = room(used, 16 << 10).expect("four 16 KiB pieces fit one heap");
            used = Some(at + (16 << 10));
        }
        assert_eq!(used, Some(PAGE));
        assert!(room(used, 16 << 10).is_none(), "the heap is full");
        // A piece larger than the heap never fits.
        assert!(room(None, PAGE + 1).is_none());
    }
}
