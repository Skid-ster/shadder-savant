//! PIX3 event markers (`LARP_PIX3=1`): `BeginEvent`/`EndEvent`/`SetMarker`
//! emitted around our command list work, so a PIX GPU capture of the title is
//! readable.
//!
//! PIX (`crate::pix`) attaches to the process and captures the D3D12 calls the
//! host records. A capture without events shows the calls alone; an event
//! names the stretch of work it brackets. The payload is the PIX3 event blob
//! (`Metadata` 2): a 64-bit header (size in qwords, event type, metadata byte,
//! timestamp), an optional colour word, and the inline string, padded to
//! 8-byte chunks. The layout is the one the title's own PIX3 markers use
//! (the fields a decoder reads), written here in the other direction.
//!
//! Everything is behind the switch, read once per process: with `LARP_PIX3`
//! unset (or not "1") a marker call is one cached boolean check, and the
//! command stream is unchanged.

use windows::Win32::Graphics::Direct3D12::{ID3D12CommandQueue, ID3D12GraphicsCommandList};

/// The `Metadata` argument of a PIX3 event blob.
const METADATA_PIX3: u32 = 2;

/// The most UTF-16 units a name keeps: its bytes, terminator and chunk padding
/// stay well inside the header's 7-bit size field (127 qwords).
pub(crate) const MAX_NAME_UNITS: usize = 256;

/// What an event does: open a named region, label a point, or close the
/// innermost region.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Kind {
    Begin,
    Marker,
    End,
}

impl Kind {
    /// The event type the PIX3 header carries.
    fn wire(self) -> u64 {
        match self {
            Kind::Begin => 1,
            Kind::Marker => 2,
            Kind::End => 0,
        }
    }
}

/// An event colour: an indexed one (1..=7, the PIX palette) or a full colour
/// word, passed to PIX exactly as the caller wrote it (its packing is PIX's).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Color {
    Indexed(u32),
    Word(u32),
}

impl Color {
    /// A colour word PIX reads as it is.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn word(word: u32) -> Self {
        Self::Word(word)
    }

    /// A PIX palette index, kept to the three bits the metadata byte has.
    pub(crate) const fn indexed(index: u32) -> Self {
        Self::Indexed(index & 0x7)
    }

    /// The palette index, for an indexed colour.
    fn index(self) -> Option<u32> {
        match self {
            Self::Indexed(index) => Some(index),
            Self::Word(_) => None,
        }
    }

    /// The full colour word, for one.
    fn word_of(self) -> Option<u32> {
        match self {
            Self::Indexed(_) => None,
            Self::Word(word) => Some(word),
        }
    }
}

/// Whether the switch is on, read once per process: a marker call must not
/// scan the environment per pass.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| enabled_from(std::env::var_os("LARP_PIX3").as_deref()))
}

/// The switch's answer for `value`: only "1" turns markers on.
pub(crate) fn enabled_from(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

/// `name` as the UTF-16LE bytes of a PIX3 string: cut to [`MAX_NAME_UNITS`]
/// units, terminated, and padded to the 8-byte chunk.
fn wide_string(name: &str) -> Vec<u8> {
    let mut units = 0usize;
    let mut bytes = Vec::with_capacity(name.len().min(MAX_NAME_UNITS) * 2 + 2);
    for c in name.chars() {
        let width = c.len_utf16();
        if units + width > MAX_NAME_UNITS {
            break;
        }
        units += width;
        let mut pair = [0u16; 2];
        for unit in c.encode_utf16(&mut pair) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes
}

/// One PIX3 event blob: header, colour word when the colour is a full one,
/// then the wide string in 8-byte chunks.
pub(crate) fn encode(kind: Kind, name: &str, color: Option<Color>) -> Vec<u8> {
    let string = wide_string(name);
    let indexed = color.and_then(Color::index);
    let full = color.and_then(Color::word_of);
    let mut meta = 0u32;
    if let Some(index) = indexed {
        meta |= (index & 0x7) << 4;
    }
    if full.is_some() {
        meta |= 0xF0;
    }
    let qwords = 1 + usize::from(full.is_some()) + string.len() / 8;
    debug_assert!(qwords <= 0x7F, "the header's size field holds 127 qwords");
    let header = (kind.wire() << 7) | (u64::from(meta) << 12) | qwords as u64;
    let mut blob = Vec::with_capacity(qwords * 8);
    blob.extend_from_slice(&header.to_le_bytes());
    if let Some(word) = full {
        blob.extend_from_slice(&u64::from(word).to_le_bytes());
    }
    blob.extend_from_slice(&string);
    blob
}

/// Where events go: a command list, a command queue, or a test recorder.
pub(crate) trait Sink {
    fn begin(&self, name: &str, color: Color);
    #[cfg_attr(not(test), allow(dead_code))]
    fn marker(&self, name: &str, color: Color);
    fn end(&self);
}

impl Sink for ID3D12GraphicsCommandList {
    fn begin(&self, name: &str, color: Color) {
        let blob = encode(Kind::Begin, name, Some(color));
        // SAFETY: a list open for recording; the event's bytes are copied when
        // it is recorded.
        unsafe { self.BeginEvent(METADATA_PIX3, Some(blob.as_ptr().cast()), blob.len() as u32) };
    }

    fn marker(&self, name: &str, color: Color) {
        let blob = encode(Kind::Marker, name, Some(color));
        // SAFETY: a list open for recording; the event's bytes are copied when
        // it is recorded.
        unsafe { self.SetMarker(METADATA_PIX3, Some(blob.as_ptr().cast()), blob.len() as u32) };
    }

    fn end(&self) {
        // SAFETY: a list open for recording, with a region open.
        unsafe { self.EndEvent() };
    }
}

impl Sink for ID3D12CommandQueue {
    fn begin(&self, name: &str, color: Color) {
        let blob = encode(Kind::Begin, name, Some(color));
        // SAFETY: the event's bytes are copied when the queue records them.
        unsafe { self.BeginEvent(METADATA_PIX3, Some(blob.as_ptr().cast()), blob.len() as u32) };
    }

    fn marker(&self, name: &str, color: Color) {
        let blob = encode(Kind::Marker, name, Some(color));
        // SAFETY: the event's bytes are copied when the queue records them.
        unsafe { self.SetMarker(METADATA_PIX3, Some(blob.as_ptr().cast()), blob.len() as u32) };
    }

    fn end(&self) {
        // SAFETY: a region open on the queue.
        unsafe { self.EndEvent() };
    }
}

/// A named region that ends when it is finished or dropped.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Scope<'a, S: Sink + ?Sized> {
    sink: Option<&'a S>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl<'a, S: Sink + ?Sized> Scope<'a, S> {
    /// Opens a region, emitting its begin event.
    pub(crate) fn open(sink: &'a S, name: &str, color: Color) -> Self {
        sink.begin(name, color);
        Self { sink: Some(sink) }
    }

    /// [`Scope::open`] only when `on`.
    pub(crate) fn maybe(sink: &'a S, name: &str, color: Color, on: bool) -> Self {
        if on { Self::open(sink, name, color) } else { Self { sink: None } }
    }

    /// Ends the region now, rather than at the drop.
    pub(crate) fn finish(mut self) {
        self.close();
    }

    fn close(&mut self) {
        if let Some(sink) = self.sink.take() {
            sink.end();
        }
    }
}

impl<S: Sink + ?Sized> Drop for Scope<'_, S> {
    fn drop(&mut self) {
        self.close();
    }
}

/// The name of a host list's event: its number and its kind.
pub(crate) fn list_name(id: u64, compute: bool) -> String {
    format!("list {id} {}", if compute { "compute" } else { "direct" })
}

/// The colour of a direct list's event.
const LIST_DIRECT: Color = Color::indexed(1);
/// The colour of a compute list's event.
const LIST_COMPUTE: Color = Color::indexed(3);

/// Opens a host list's region, behind the switch.
pub(crate) fn begin_list(list: &ID3D12GraphicsCommandList, id: u64, compute: bool) {
    if enabled() {
        list.begin(&list_name(id, compute), if compute { LIST_COMPUTE } else { LIST_DIRECT });
    }
}

/// Closes a host list's region, behind the switch.
pub(crate) fn end_list(list: &ID3D12GraphicsCommandList) {
    if enabled() {
        list.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsStr;

    #[derive(Clone, Debug, PartialEq)]
    enum Recorded {
        Begin(String, Color),
        Marker(String, Color),
        End,
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<Recorded>>);

    impl Recorder {
        fn events(&self) -> Vec<Recorded> {
            self.0.borrow().clone()
        }
    }

    impl Sink for Recorder {
        fn begin(&self, name: &str, color: Color) {
            self.0.borrow_mut().push(Recorded::Begin(name.to_string(), color));
        }

        fn marker(&self, name: &str, color: Color) {
            self.0.borrow_mut().push(Recorded::Marker(name.to_string(), color));
        }

        fn end(&self) {
            self.0.borrow_mut().push(Recorded::End);
        }
    }

    /// Reads a V2 event blob the way the PIX3 layout puts it together: the
    /// header's size, type, metadata byte, the optional colour, the wide
    /// inline string.
    fn decode(blob: &[u8]) -> (Kind, String, Option<u32>) {
        assert_eq!(blob.len() % 8, 0, "a blob is whole qwords");
        let header = u64::from_le_bytes(blob[0..8].try_into().unwrap());
        let size = (header & 0x7F) as usize;
        assert_eq!(size * 8, blob.len(), "the header states the blob's size");
        let kind = match (header >> 7) & 0x1F {
            1 => Kind::Begin,
            2 => Kind::Marker,
            0 => Kind::End,
            other => panic!("event type {other}"),
        };
        let meta = ((header >> 12) & 0xFF) as u32;
        let mut at = 8;
        let color = if meta & 0xF0 == 0xF0 {
            let word = u32::from_le_bytes(blob[at..at + 4].try_into().unwrap());
            at += 8;
            Some(word)
        } else if meta & 0xF0 != 0 {
            Some((meta >> 4) & 0x7)
        } else {
            None
        };
        let mut units = Vec::new();
        while at + 1 < blob.len() {
            let unit = u16::from_le_bytes([blob[at], blob[at + 1]]);
            at += 2;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        (kind, String::from_utf16(&units).unwrap(), color)
    }

    #[test]
    fn the_switch_is_on_only_for_one() {
        assert!(enabled_from(Some(OsStr::new("1"))));
        for off in [Some(OsStr::new("0")), Some(OsStr::new("")), Some(OsStr::new("on")), None] {
            assert!(!enabled_from(off), "{off:?}");
        }
    }

    #[test]
    fn a_begin_event_round_trips_through_the_pix3_layout() {
        let color = Color::word(0x1122_3344);
        let (kind, name, seen) = decode(&encode(Kind::Begin, "ShadowPass", Some(color)));
        assert_eq!(kind, Kind::Begin);
        assert_eq!(name, "ShadowPass");
        assert_eq!(seen, Some(0x1122_3344));
    }

    #[test]
    fn a_marker_event_keeps_its_type() {
        let (kind, name, _) = decode(&encode(Kind::Marker, "HiZ", None));
        assert_eq!(kind, Kind::Marker);
        assert_eq!(name, "HiZ");
    }

    #[test]
    fn an_indexed_colour_rides_the_metadata_byte() {
        let blob = encode(Kind::Marker, "Pass", Some(Color::indexed(3)));
        let (_, _, color) = decode(&blob);
        assert_eq!(color, Some(3));
        // No colour word: the same size as the event without a colour.
        assert_eq!(blob.len(), encode(Kind::Marker, "Pass", None).len());
    }

    #[test]
    fn a_full_colour_is_a_word_after_the_header() {
        let color = Color::word(0xAABB_CCDD);
        let blob = encode(Kind::Begin, "Pass", Some(color));
        // One colour word more than the same event without a colour.
        assert_eq!(blob.len(), encode(Kind::Begin, "Pass", None).len() + 8);
        assert_eq!(u32::from_le_bytes(blob[8..12].try_into().unwrap()), 0xAABB_CCDD);
    }

    #[test]
    fn the_string_rides_whole_eight_byte_chunks() {
        for name in ["", "a", "1234567", "12345678", "a name longer than one chunk"] {
            let blob = encode(Kind::Marker, name, None);
            assert_eq!(blob.len() % 8, 0, "{name:?}");
            assert_eq!(decode(&blob).1, name);
        }
    }

    #[test]
    fn a_name_is_cut_to_the_event_cap() {
        let long = "x".repeat(4096);
        let (_, name, _) = decode(&encode(Kind::Begin, &long, None));
        assert_eq!(name.chars().count(), MAX_NAME_UNITS);
    }

    #[test]
    fn a_scope_brackets_its_work_and_nests() {
        let recorder = Recorder::default();
        let outer_color = Color::indexed(1);
        let inner_color = Color::indexed(2);
        {
            let outer = Scope::open(&recorder, "outer", outer_color);
            {
                let _inner = Scope::open(&recorder, "inner", inner_color);
            }
            outer.finish();
        }
        assert_eq!(
            recorder.events(),
            vec![
                Recorded::Begin("outer".to_string(), outer_color),
                Recorded::Begin("inner".to_string(), inner_color),
                Recorded::End,
                Recorded::End,
            ]
        );
    }

    #[test]
    fn an_inactive_scope_records_nothing() {
        let recorder = Recorder::default();
        drop(Scope::maybe(&recorder, "off", Color::indexed(1), false));
        assert!(recorder.events().is_empty());
    }

    #[test]
    fn a_scope_ended_by_drop_ends_once() {
        let recorder = Recorder::default();
        {
            let _scope = Scope::open(&recorder, "once", Color::indexed(2));
        }
        assert_eq!(
            recorder.events(),
            vec![Recorded::Begin("once".to_string(), Color::indexed(2)), Recorded::End]
        );
    }

    #[test]
    fn a_marker_reaches_the_sink() {
        let recorder = Recorder::default();
        recorder.marker("point", Color::indexed(4));
        assert_eq!(recorder.events(), vec![Recorded::Marker("point".to_string(), Color::indexed(4))]);
    }

    #[test]
    fn list_names_say_the_kind_and_id() {
        assert_eq!(list_name(7, false), "list 7 direct");
        assert_eq!(list_name(7, true), "list 7 compute");
    }
}
