//! 5.1 Side->Back speaker relabel for Windows spatial audio (#275, ported
//! from larp more-better's `audio/spatial.rs`).
//!
//! On 6-channel Windows 5.1 endpoints configured as Back L/R
//! (`dwChannelMask == 0x3F`, no Side speakers), Windows Sonic / Spatial Audio
//! discards `AudioObjectType_SideLeft` (0x20) and `AudioObjectType_SideRight`
//! (0x40) unless relabeled to `BackLeft` (0x80) / `BackRight` (0x100).
//! Stereo, 5.1-side (0x60F), 7.1 (0x63F) and Atmos/Spatial endpoints are left
//! untouched.
//!
//! `LARP_AUDIO_51_REMAP=1` (or `on`/`true`) opts in; the default is off, so
//! nothing observable changes unless asked. This differs from upstream, which
//! defaults the relabel on: our tree keeps host-facing behaviour behind a
//! switch by default.
//!
//! Installed from `device::probe` on the default render `IMMDevice`:
//! `IMMDevice::Activate` (find the spatial client and the endpoint layout),
//! `ISpatialAudioClient::ActivateSpatialAudioStream` (relabel the static
//! object mask) and `ISpatialAudioObjectRenderStream::ActivateSpatialAudioObject`
//! (relabel Side objects to Back on a relabeled stream).

use std::mem::{ManuallyDrop, offset_of};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClient_Vtbl, IMMDevice_Vtbl, ISpatialAudioClient, ISpatialAudioClient_Vtbl,
    ISpatialAudioObjectRenderStream, ISpatialAudioObjectRenderStream_Vtbl,
    SpatialAudioObjectRenderStreamActivationParams, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::{Com::StructuredStorage::PROPVARIANT, Variant::VT_BLOB};
use windows::core::{GUID, Interface};

use super::{E_FAIL, Hook, Obj, release, table};
use crate::modules::audio::telemetry;

type Activate =
    unsafe extern "system" fn(Obj, *const GUID, u32, *const PROPVARIANT, *mut Obj) -> i32;
type ActivateStream =
    unsafe extern "system" fn(Obj, *const PROPVARIANT, *const GUID, *mut Obj) -> i32;
type ActivateObject = unsafe extern "system" fn(Obj, i32, *mut Obj) -> i32;
type MixFormat = unsafe extern "system" fn(Obj, *mut *mut WAVEFORMATEX) -> i32;

const ACTIVATE: usize = offset_of!(IMMDevice_Vtbl, Activate) / size_of::<usize>();
const ACTIVATE_STREAM: usize =
    offset_of!(ISpatialAudioClient_Vtbl, ActivateSpatialAudioStream) / size_of::<usize>();
const ACTIVATE_OBJECT: usize =
    offset_of!(ISpatialAudioObjectRenderStream_Vtbl, ActivateSpatialAudioObject) / size_of::<usize>();
const MIX_FORMAT: usize = offset_of!(IAudioClient_Vtbl, GetMixFormat) / size_of::<usize>();

static DEVICE: Hook = Hook::new();
static CLIENT: Hook = Hook::new();
static STREAM_OBJECT: Hook = Hook::new();

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SPEAKER_51_BACK_MASK: u32 = 0x3F;
const AUDIO_OBJECT_SIDE_LEFT: i32 = 0x20;
const AUDIO_OBJECT_SIDE_RIGHT: i32 = 0x40;
const AUDIO_OBJECT_BACK_LEFT: i32 = 0x80;
const AUDIO_OBJECT_BACK_RIGHT: i32 = 0x100;
const AUDIO_OBJECT_SIDES: i32 = AUDIO_OBJECT_SIDE_LEFT | AUDIO_OBJECT_SIDE_RIGHT;
const AUDIO_OBJECT_BACKS: i32 = AUDIO_OBJECT_BACK_LEFT | AUDIO_OBJECT_BACK_RIGHT;
const MAX_ACTIVATION_BLOB_BYTES: usize = 64 * 1024;

fn is_51_back_endpoint(channels: u16, format_tag: u16, cb_size: u16, channel_mask: u32) -> bool {
    channels == 6
        && format_tag == WAVE_FORMAT_EXTENSIBLE
        && cb_size >= 22
        && channel_mask == SPEAKER_51_BACK_MASK
}

fn remap_static_mask_for_51_back(mask: i32, endpoint_is_51_back: bool) -> Option<i32> {
    if endpoint_is_51_back
        && (mask & AUDIO_OBJECT_SIDES) == AUDIO_OBJECT_SIDES
        && (mask & AUDIO_OBJECT_BACKS) == 0
    {
        Some((mask & !AUDIO_OBJECT_SIDES) | AUDIO_OBJECT_BACKS)
    } else {
        None
    }
}

fn remap_object_kind_for_51_back(kind: i32, relabeled: bool) -> i32 {
    if !relabeled {
        return kind;
    }
    match kind {
        AUDIO_OBJECT_SIDE_LEFT => AUDIO_OBJECT_BACK_LEFT,
        AUDIO_OBJECT_SIDE_RIGHT => AUDIO_OBJECT_BACK_RIGHT,
        other => other,
    }
}

fn remap_51_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

fn remap_51_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| remap_51_enabled_from(std::env::var("LARP_AUDIO_51_REMAP").ok().as_deref()))
}

/// A small bounded object -> flag map. The spatial endpoint and stream objects
/// come and go, so entries are overwritten round-robin instead of growing.
struct RecentFlags {
    values: [(usize, bool); 8],
    next: usize,
}

impl RecentFlags {
    const fn new() -> Mutex<Self> {
        Mutex::new(Self {
            values: [(0, false); 8],
            next: 0,
        })
    }

    fn set(&mut self, obj: Obj, value: bool) {
        let key = obj as usize;
        if let Some(entry) = self.values.iter_mut().find(|(id, _)| *id == key) {
            entry.1 = value;
        } else {
            self.values[self.next] = (key, value);
            self.next = (self.next + 1) % self.values.len();
        }
    }

    fn get(&self, obj: Obj) -> bool {
        self.values
            .iter()
            .find(|(id, _)| *id == obj as usize)
            .is_some_and(|(_, value)| *value)
    }
}

static ENDPOINT_IS_51_BACK: Mutex<RecentFlags> = RecentFlags::new();
static RELABELED_STREAMS: Mutex<RecentFlags> = RecentFlags::new();

pub(super) fn install(device: Obj) -> bool {
    // SAFETY: the probe passes its live IMMDevice.
    DEVICE.install(
        unsafe { table(device) },
        ACTIVATE,
        activate as Activate as usize,
    )
}

unsafe extern "system" fn activate(
    this: Obj,
    iid: *const GUID,
    context: u32,
    params: *const PROPVARIANT,
    out: *mut Obj,
) -> i32 {
    // SAFETY: this hook is installed only on IMMDevice::Activate.
    unsafe {
        let Some(address) = DEVICE.original(table(this)) else {
            return E_FAIL;
        };
        let original = std::mem::transmute::<usize, Activate>(address);
        let hr = original(this, iid, context, params, out);
        if hr >= 0
            && iid.as_ref() == Some(&ISpatialAudioClient::IID)
            && !out.is_null()
            && !(*out).is_null()
        {
            let is_51_back = endpoint_is_51_back(original, this, context);
            ENDPOINT_IS_51_BACK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set(*out, is_51_back);
            if !CLIENT.install(
                table(*out),
                ACTIVATE_STREAM,
                activate_stream as ActivateStream as usize,
            ) {
                tracing::warn!("audio spatial client: diagnostics hook unavailable");
            }
        }
        hr
    }
}

/// Reads the endpoint's mix format through its own `IAudioClient` and reports
/// whether it is a 6-channel extensible 5.1-Back (0x3F) layout.
unsafe fn endpoint_is_51_back(activate: Activate, device: Obj, context: u32) -> bool {
    let mut audio_client = std::ptr::null_mut();
    // SAFETY: GetMixFormat on an IAudioClient from this same endpoint.
    unsafe {
        if activate(
            device,
            &IAudioClient::IID,
            context,
            std::ptr::null(),
            &mut audio_client,
        ) < 0
            || audio_client.is_null()
        {
            return false;
        }
        let mix_format =
            std::mem::transmute::<usize, MixFormat>(*table(audio_client).add(MIX_FORMAT));
        let mut format = std::ptr::null_mut();
        let is_51_back = if mix_format(audio_client, &mut format) >= 0 && !format.is_null() {
            let channels = (*format).nChannels;
            let tag = (*format).wFormatTag;
            let cb_size = (*format).cbSize;
            let mask = if tag == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 {
                let ext = format.cast::<WAVEFORMATEXTENSIBLE>();
                std::ptr::addr_of!((*ext).dwChannelMask).read_unaligned()
            } else {
                0
            };
            is_51_back_endpoint(channels, tag, cb_size, mask)
        } else {
            false
        };
        if !format.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(format.cast()));
        }
        release(audio_client);
        is_51_back
    }
}

/// Attempts to copy a `VT_BLOB` activation `PROPVARIANT` and remap
/// `SideLeft|SideRight` (`0x60`) to `BackLeft|BackRight` (`0x180`) for 6-channel
/// `0x3F` 5.1 endpoints. Returns the copied blob (which owns the buffer the
/// copied `PROPVARIANT` points at) and the non-dropping `PROPVARIANT` copy.
unsafe fn try_build_51_back_params(
    params: *const PROPVARIANT,
    endpoint_is_51_back: bool,
) -> Option<(Vec<u8>, ManuallyDrop<PROPVARIANT>)> {
    if !endpoint_is_51_back || !remap_51_enabled() {
        return None;
    }
    // SAFETY: inspect the caller's PROPVARIANT blob without taking ownership.
    unsafe {
        let raw = params.as_ref()?;
        let inner = &*raw.Anonymous.Anonymous;
        if inner.vt != VT_BLOB {
            return None;
        }
        let blob = inner.Anonymous.blob;
        let len = blob.cbSize as usize;
        if len < size_of::<SpatialAudioObjectRenderStreamActivationParams>()
            || len > MAX_ACTIVATION_BLOB_BYTES
            || blob.pBlobData.is_null()
        {
            return None;
        }
        let mask_offset = offset_of!(
            SpatialAudioObjectRenderStreamActivationParams,
            StaticObjectTypeMask
        );
        let orig_mask = blob.pBlobData.add(mask_offset).cast::<i32>().read_unaligned();
        let new_mask = remap_static_mask_for_51_back(orig_mask, true)?;

        let mut copy = std::slice::from_raw_parts(blob.pBlobData, len).to_vec();
        copy.as_mut_ptr()
            .add(mask_offset)
            .cast::<i32>()
            .write_unaligned(new_mask);

        // Shallow bit-copy wrapped in `ManuallyDrop` so `PropVariantClear` never
        // runs on our stack copy (the caller owns the real PROPVARIANT; `copy`
        // owns the temporary blob buffer for the duration of `original(...)`).
        let mut modified = ManuallyDrop::new(std::ptr::read(raw));
        (*modified.Anonymous.Anonymous).Anonymous.blob.pBlobData = copy.as_mut_ptr();
        Some((copy, modified))
    }
}

unsafe extern "system" fn activate_stream(
    this: Obj,
    params: *const PROPVARIANT,
    iid: *const GUID,
    out: *mut Obj,
) -> i32 {
    // SAFETY: this hook is installed only on ISpatialAudioClient's slot.
    unsafe {
        let Some(address) = CLIENT.original(table(this)) else {
            return E_FAIL;
        };
        let original = std::mem::transmute::<usize, ActivateStream>(address);
        let is_render_stream = iid.as_ref() == Some(&ISpatialAudioObjectRenderStream::IID);
        let endpoint_is_51_back = is_render_stream
            && ENDPOINT_IS_51_BACK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(this);

        let mut relabeled = false;
        let hr = if let Some((_blob_storage, modified)) =
            try_build_51_back_params(params, endpoint_is_51_back)
        {
            let relabeled_hr = original(this, &*modified, iid, out);
            if relabeled_hr >= 0 {
                relabeled = true;
                relabeled_hr
            } else {
                tracing::warn!(
                    hresult = format_args!("{:#010x}", relabeled_hr as u32),
                    "audio spatial stream: 5.1 Side->Back relabeled activation failed; falling back to original mask"
                );
                original(this, params, iid, out)
            }
        } else {
            original(this, params, iid, out)
        };

        if hr >= 0 && is_render_stream && !out.is_null() && !(*out).is_null() {
            RELABELED_STREAMS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set(*out, relabeled);
            if relabeled {
                telemetry::SPATIAL_RELABELED.hit();
                if !STREAM_OBJECT.install(
                    table(*out),
                    ACTIVATE_OBJECT,
                    activate_object as ActivateObject as usize,
                ) {
                    tracing::warn!("audio spatial stream: 5.1 Side->Back ActivateSpatialAudioObject hook unavailable");
                }
            }
        }
        hr
    }
}

unsafe extern "system" fn activate_object(this: Obj, kind: i32, out: *mut Obj) -> i32 {
    // SAFETY: installed only on the recognized spatial render-stream slot.
    unsafe {
        let Some(address) = STREAM_OBJECT.original(table(this)) else {
            return E_FAIL;
        };
        let original = std::mem::transmute::<usize, ActivateObject>(address);
        let relabeled = RELABELED_STREAMS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(this);
        let effective_kind = remap_object_kind_for_51_back(kind, relabeled);
        if effective_kind != kind {
            telemetry::SPATIAL_OBJECT_REMAP.hit();
        }
        original(this, effective_kind, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_51_back_detection_matches_only_6ch_0x3f_extensible() {
        // Stereo (2ch, 0x3) -> untouched.
        assert!(!is_51_back_endpoint(2, WAVE_FORMAT_EXTENSIBLE, 22, 0x3));
        // Standard Windows 5.1 back-channel layout (6ch, 0x3F) -> matches.
        assert!(is_51_back_endpoint(6, WAVE_FORMAT_EXTENSIBLE, 22, 0x3F));
        assert!(is_51_back_endpoint(6, WAVE_FORMAT_EXTENSIBLE, 40, 0x3F));
        // 5.1 side-channel layout (6ch, 0x60F) -> untouched.
        assert!(!is_51_back_endpoint(6, WAVE_FORMAT_EXTENSIBLE, 22, 0x60F));
        // 7.1 surround (8ch, 0x63F) -> untouched.
        assert!(!is_51_back_endpoint(8, WAVE_FORMAT_EXTENSIBLE, 22, 0x63F));
        // Non-extensible PCM or truncated cbSize -> untouched.
        assert!(!is_51_back_endpoint(6, 1, 22, 0x3F));
        assert!(!is_51_back_endpoint(6, WAVE_FORMAT_EXTENSIBLE, 18, 0x3F));
    }

    #[test]
    fn static_mask_and_object_remap_preserve_stereo_51_side_and_71() {
        // 5.1 static mask with FL|FR|FC|LFE|SideL|SideR (0x7F) on 0x3F endpoint -> remaps 0x60 -> 0x180 (0x19F).
        let mask_51_side = 0x02 | 0x04 | 0x08 | 0x10 | AUDIO_OBJECT_SIDES;
        let expected_51_back = 0x02 | 0x04 | 0x08 | 0x10 | AUDIO_OBJECT_BACKS;
        assert_eq!(remap_static_mask_for_51_back(mask_51_side, true), Some(expected_51_back));
        // Same mask on non-0x3F endpoint (stereo, 5.1-side 0x60F, 7.1 0x63F, Atmos) -> untouched.
        assert_eq!(remap_static_mask_for_51_back(mask_51_side, false), None);
        // 7.1 mask already containing BackL|BackR (0x180) -> untouched even if endpoint is 0x3F.
        let mask_71 = mask_51_side | AUDIO_OBJECT_BACKS;
        assert_eq!(remap_static_mask_for_51_back(mask_71, true), None);
        // Stereo / quad without both side bits -> untouched.
        assert_eq!(remap_static_mask_for_51_back(0x02 | 0x04, true), None);
        assert_eq!(remap_static_mask_for_51_back(0x02 | 0x04 | AUDIO_OBJECT_SIDE_LEFT, true), None);

        // Object activation remaps only SideL/SideR on relabeled streams.
        assert_eq!(remap_object_kind_for_51_back(AUDIO_OBJECT_SIDE_LEFT, true), AUDIO_OBJECT_BACK_LEFT);
        assert_eq!(remap_object_kind_for_51_back(AUDIO_OBJECT_SIDE_RIGHT, true), AUDIO_OBJECT_BACK_RIGHT);
        assert_eq!(remap_object_kind_for_51_back(0x02, true), 0x02); // FrontLeft
        assert_eq!(remap_object_kind_for_51_back(0x01, true), 0x01); // Dynamic
        assert_eq!(remap_object_kind_for_51_back(AUDIO_OBJECT_SIDE_LEFT, false), AUDIO_OBJECT_SIDE_LEFT);
        assert_eq!(remap_object_kind_for_51_back(AUDIO_OBJECT_SIDE_RIGHT, false), AUDIO_OBJECT_SIDE_RIGHT);
    }

    #[test]
    fn the_51_relabel_switch_is_opt_in_and_accepts_on_aliases() {
        assert!(!remap_51_enabled_from(None));
        assert!(!remap_51_enabled_from(Some("")));
        assert!(!remap_51_enabled_from(Some("0")));
        assert!(!remap_51_enabled_from(Some("off")));
        assert!(!remap_51_enabled_from(Some("false")));
        assert!(!remap_51_enabled_from(Some("bogus")));
        assert!(remap_51_enabled_from(Some("1")));
        assert!(remap_51_enabled_from(Some(" ON ")));
        assert!(remap_51_enabled_from(Some("True")));
    }

    #[test]
    fn recent_flags_are_bounded_and_keyed_by_object() {
        let mut flags = RecentFlags::new().into_inner().unwrap_or_else(|e| e.into_inner());
        let first = std::ptr::without_provenance_mut(0x1000);
        let second = std::ptr::without_provenance_mut(0x2000);
        flags.set(first, true);
        assert!(flags.get(first));
        assert!(!flags.get(second));
        flags.set(first, false);
        assert!(!flags.get(first));
        for i in 0..64 {
            flags.set(std::ptr::without_provenance_mut(0x1000 + i * 0x10), true);
        }
        assert!(flags.get(std::ptr::without_provenance_mut(0x1000 + 63 * 0x10)));
        assert_eq!(flags.values.len(), 8);
    }
}
