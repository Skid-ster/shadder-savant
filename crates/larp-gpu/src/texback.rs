//! Textures shaders write that the title's own code then reads from title
//! memory.
//!
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here the
//! layer keeps a readback buffer per such texture and answers the title's
//! readers with it (`crate::copyback::buffers`): title memory holds what it
//! held before, nothing is landed there (`crate::copyback::buffers:36-37`).
//! A title that reads the texture's *memory* rather than the buffer we hand
//! it therefore reads stale bytes. This module optionally puts the texels
//! back: for textures whose kind is listed in `LARP_TEXTURE_BACK`
//! (comma-separated `<width>x<height>f<format>`, decimal; empty or unset for
//! none), after the copy into the readback buffer has run, its texels are
//! tiled into the console layout and written into the texture's title
//! memory, as the console's GPU would have left them.
//!
//! Ported in concept from VIctory Bogdy's `texback.rs`
//! (DexNom/VIctory, GPL-3.0-or-later, via `forks/victory-bogdy`).
//!
//! Default off: with no kinds listed this module makes no buffer, records
//! nothing and writes no title memory, so the data flow is unchanged.
//!
//! Limits (the fork's too, and more here): the copy covers subresource 0
//! only (`crate::copyback::buffers` copies the first subresource), so only
//! mip 0, slice 0 of the first plane lands; a title read between the write
//! and the landing sees the frame before; landing happens when the
//! submission has run, and one readback buffer per texture means a copy of
//! a later submission may already have overwritten an earlier one; and a
//! title destination whose pages are not all mapped is left as it is by
//! `crate::host::copy_mapped`.

use std::sync::Mutex;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;

use larp_formats::texture::{Error, Layout};

use crate::object::This;

/// The texture kinds to land: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        let list = std::env::var("LARP_TEXTURE_BACK").unwrap_or_default();
        let kinds = parse_kinds(&list);
        if !kinds.is_empty() {
            tracing::info!(
                ?kinds,
                "textures of these kinds that shaders write are landed in title memory (LARP_TEXTURE_BACK)"
            );
        }
        kinds
    })
}

/// Parses a `LARP_TEXTURE_BACK` list. `0`, an empty entry or a malformed one
/// is skipped.
fn parse_kinds(list: &str) -> Vec<(u64, u32, u32)> {
    list.split(',')
        .filter_map(|k| {
            let k = k.trim();
            if k.is_empty() || k == "0" {
                return None;
            }
            let (size, format) = k.split_once('f')?;
            let (width, height) = size.split_once('x')?;
            Some((width.parse().ok()?, height.parse().ok()?, format.parse().ok()?))
        })
        .collect()
}

/// A texture's landing: the readback buffer's mapped bytes, the copy's
/// footprint, the console layout and the title memory they go to.
pub(crate) struct Landing {
    /// The readback buffer's mapping (mapped for the buffer's life).
    data: usize,
    /// Bytes mapped there.
    mapped: usize,
    /// Subresources copied: one footprint and its rows each.
    parts: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
    /// The console layout of the texture.
    layout: Layout,
    /// The texture's title memory and its layout's bytes.
    at: usize,
    bytes: usize,
    /// Width, height, format (for the log).
    kind: (u64, u32, u32),
    /// The tiled image, kept between landings.
    scratch: Mutex<Vec<u8>>,
}

impl Landing {
    /// The landing for texture `resource` (`desc` its description, `data`
    /// the readback buffer's mapping of `mapped` bytes, `footprint` and
    /// `rows` the copy's), if its kind is listed. `None` with no kinds
    /// listed: nothing is made or written.
    pub(crate) fn new(
        resource: This,
        desc: &crate::resource::ResourceDesc,
        data: usize,
        mapped: u64,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: u32,
    ) -> Option<Landing> {
        let kinds = kinds();
        if kinds.is_empty() {
            return None;
        }
        let texture = crate::resource::texture_layout(desc)?;
        let layout = texture.planes.first()?.layout.clone();
        let kind = desc.kind();
        if !kinds.contains(&kind) {
            return None;
        }
        let (at, _) = crate::resource::texture_memory(resource)?;
        let at = at as usize;
        let bytes = usize::try_from(layout.size).ok()?;
        let mapped = usize::try_from(mapped).ok()?;
        if at == 0 || bytes == 0 || mapped == 0 || at.checked_add(bytes).is_none() {
            return None;
        }
        tracing::debug!(
            at = format_args!("{at:#x}"),
            bytes,
            ?kind,
            "landing: a texture the card writes and the CPU reads is landed in title memory"
        );
        Some(Landing {
            data,
            mapped,
            parts: vec![(footprint, rows)],
            layout,
            at,
            bytes,
            kind,
            scratch: Mutex::new(Vec::new()),
        })
    }
}

/// Tiles each subresource of `parts` from the linear `mapped` bytes into
/// `tiled` (the texture's console layout, [`Layout`]). Subresource `i` is
/// mip `i % mips` of slice `i / mips`; its rows are at its footprint's
/// pitch and its copy ends where the next footprint begins (or at the
/// mapping's end).
fn land_subresources(
    tiled: &mut [u8],
    layout: &Layout,
    mips: u32,
    parts: &[(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)],
    mapped: &[u8],
) -> Result<(), Error> {
    let mips = mips.max(1);
    for (i, (footprint, rows)) in parts.iter().enumerate() {
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        // A copy ends where the next footprint begins, or at the mapping's end.
        let end = parts.get(i + 1).map_or(mapped.len(), |(next, _)| next.Offset as usize);
        let start = footprint.Offset as usize;
        let depth_pitch = pitch.checked_mul(*rows as usize).ok_or(Error::TooSmall)?;
        let linear = mapped.get(start..end).ok_or(Error::TooSmall)?;
        layout.tile(tiled, mip, slice, linear, pitch, depth_pitch)?;
    }
    Ok(())
}

/// The copy whose `Landing` this is has run: its texels into title memory.
pub(crate) fn land(landing: &Landing) {
    let mut scratch = landing.scratch.lock().unwrap_or_else(|e| e.into_inner());
    scratch.clear();
    scratch.resize(landing.bytes, 0);
    // The texture's title memory may be partly unmapped; such a destination
    // is left as it is.
    crate::host::copy_mapped(scratch.as_mut_ptr(), landing.at as *const u8, landing.bytes, false);
    // SAFETY: the readback buffer is mapped for its life and holds `mapped`
    // bytes; it is not unmapped before the buffer is released.
    let mapped = unsafe { std::slice::from_raw_parts(landing.data as *const u8, landing.mapped) };
    match land_subresources(&mut scratch, &landing.layout, landing.layout.desc.mips, &landing.parts, mapped) {
        Ok(()) => {
            crate::host::copy_mapped(landing.at as *mut u8, scratch.as_ptr(), landing.bytes, true);
        }
        Err(e) => {
            static SEEN: Mutex<Vec<(u64, u32, u32)>> = Mutex::new(Vec::new());
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.contains(&landing.kind) {
                seen.push(landing.kind);
                tracing::warn!(
                    ?e,
                    kind = ?landing.kind,
                    at = format_args!("{:#x}", landing.at),
                    desc = ?landing.layout.desc,
                    "a texture's texels could not be landed in title memory (logged once per kind)"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};

    #[test]
    fn kinds_are_parsed_and_malformed_entries_skipped() {
        assert_eq!(parse_kinds(""), vec![]);
        assert_eq!(parse_kinds("0"), vec![]);
        assert_eq!(parse_kinds("256x256f41, 64x64f10"), vec![(256, 256, 41), (64, 64, 10)]);
        assert_eq!(parse_kinds("256x256,64x64f10,junkf1"), vec![(64, 64, 10)]);
    }

    #[test]
    fn a_level_lands_at_the_addresses_its_layout_gives() {
        let texture = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 1,
            format: 41,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        })
        .unwrap();
        let layout = &texture.planes[0].layout;
        let mip = layout.mips[0];
        let element = layout.desc.element_bytes as usize;
        let pitch = mip.pitch as usize * element;
        let rows = mip.rows;
        let mut linear = vec![0u8; pitch * rows as usize];
        for y in 0..layout.desc.height {
            for x in 0..layout.desc.width {
                let value = (y * layout.desc.width + x) as f32;
                let at = y as usize * pitch + x as usize * element;
                linear[at..at + element].copy_from_slice(&value.to_le_bytes());
            }
        }
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        footprint.Footprint.RowPitch = pitch as u32;
        footprint.Footprint.Width = layout.desc.width;
        footprint.Footprint.Height = layout.desc.height;
        footprint.Footprint.Depth = 1;
        let mut tiled = vec![0u8; layout.size as usize];
        land_subresources(&mut tiled, layout, 1, &[(footprint, rows)], &linear).unwrap();
        for y in 0..layout.desc.height {
            for x in 0..layout.desc.width {
                let at = layout.offset(0, x, y, 0).unwrap() as usize;
                let got = f32::from_le_bytes(tiled[at..at + element].try_into().unwrap());
                assert_eq!(got, (y * layout.desc.width + x) as f32, "texel {x},{y}");
            }
        }
    }
}
