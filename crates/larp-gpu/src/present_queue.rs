//! A dedicated `DIRECT` queue for the swap chain, when asked for.
//!
//! A present runs on the queue its swap chain was made on, behind every list
//! submitted to that queue before it. On the title's graphics queue our own
//! presents queue behind the title's draws of the next frame. On a dedicated
//! high-priority `PresentQueue`, a present waits only for the work that made
//! its picture, never behind later title draws.
//!
//! `LARP_PRESENT_QUEUE` is OFF when unset (this port is opt-in); `1`, `on` or
//! `fallback` turns it on and `0`, `off`, `false` or `no` turns it off. Only a
//! swap chain that no frame generation or Frame Warp writes on the graphics
//! queue may own it ([`can_own`]): those still present on the graphics queue,
//! in the order they always had ([`route`]).
//!
//! On Windows a list that writes a swap chain's buffer may run only on the
//! swap chain's own queue: one on the graphics queue has the device removed
//! at the present (`DXGI_ERROR_ACCESS_DENIED`). So the title's picture is made
//! in a `staging` texture on the graphics queue and a list here copies that
//! into the buffer before `Present()` ([`Present::copy_to_back`]).
//!
//! Ported from upstream larp-gpu `present_queue.rs` (v0.8.1). Left out here:
//! NVAPI out-of-band tagging (a separate optional layer), Reflex async frame
//! markers, and the pacing log gate. The ownership, staging, quarantine and
//! drain rules are kept.

use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

/// Explicit GPU queue drain outcome.
///
/// `GetCompletedValue() == u64::MAX` is D3D12's device-removal sentinel and is
/// NEVER treated as successful completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    Drained,
    TimedOut,
    DeviceRemoved,
}

impl DrainOutcome {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::DeviceRemoved, _) | (_, Self::DeviceRemoved) => Self::DeviceRemoved,
            (Self::TimedOut, _) | (_, Self::TimedOut) => Self::TimedOut,
            (Self::Drained, Self::Drained) => Self::Drained,
        }
    }
}

pub(crate) fn classify_drain(signalled: bool, completed: u64, target: u64) -> DrainOutcome {
    if completed == u64::MAX {
        return DrainOutcome::DeviceRemoved;
    }
    if !signalled {
        return DrainOutcome::TimedOut;
    }
    if completed >= target {
        DrainOutcome::Drained
    } else {
        DrainOutcome::TimedOut
    }
}

/// The queue a present runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// On the swap chain's dedicated present queue.
    Dedicated,
    /// On the graphics queue, the swap chain's own there.
    Graphics(GraphicsWhy),
}

/// Why a present stays on the graphics queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GraphicsWhy {
    /// No dedicated present queue owns the swap chain.
    NoQueue,
    /// Frame generation writes the swap chain's buffer on the graphics
    /// queue: its presents keep the order they always had.
    FrameGeneration,
    /// Frame Warp writes the swap chain's buffer there too.
    FrameWarp,
}

/// The queue a present runs on: the dedicated one only when it owns the swap
/// chain and neither frame generation nor Frame Warp needs the graphics
/// queue's order for the buffer.
pub(crate) fn route(queue: bool, frame_generation: bool, frame_warp: bool) -> Route {
    if !queue {
        return Route::Graphics(GraphicsWhy::NoQueue);
    }
    if frame_generation {
        return Route::Graphics(GraphicsWhy::FrameGeneration);
    }
    if frame_warp {
        return Route::Graphics(GraphicsWhy::FrameWarp);
    }
    Route::Dedicated
}

/// Whether a dedicated present queue may own the swap chain: frame
/// generation and Frame Warp render the swap chain's buffer on the graphics
/// queue in this build, so their ordering is kept there ([`route`]).
pub(crate) fn can_own(frame_generation: bool, frame_warp: bool) -> bool {
    route(true, frame_generation, frame_warp) == Route::Dedicated
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tried {
    Sent(u64),
    Unsent,
}

fn free_or_new<T>(
    lists: &mut Vec<T>,
    done: u64,
    mut sent: impl FnMut(&mut T) -> &mut u64,
    new: impl FnOnce() -> Option<T>,
) -> Option<usize> {
    if let Some(i) = lists.iter_mut().position(|l| *sent(l) <= done) {
        return Some(i);
    }
    let made = new()?;
    lists.push(made);
    Some(lists.len() - 1)
}

fn settle<T>(
    lists: &mut Vec<T>,
    index: usize,
    tried: Tried,
    mut sent: impl FnMut(&mut T) -> &mut u64,
) {
    match tried {
        Tried::Sent(v) => *sent(&mut lists[index]) = v,
        Tried::Unsent => {
            lists.swap_remove(index);
        }
    }
}

pub(crate) struct PresentQueue {
    queue: ID3D12CommandQueue,
    /// Signalled on the graphics queue, waited for on this one.
    behind: ID3D12Fence,
    behind_sent: Signals,
    /// Signalled on this queue behind each present.
    after: ID3D12Fence,
    after_sent: Presents,
    /// Signalled on this queue for [`PresentQueue::idle`].
    idle: ID3D12Fence,
    idle_sent: AtomicU64,
    /// Auto-reset event for [`PresentQueue::idle`], as `usize`.
    event: usize,
    /// Set if `ExecuteCommandLists` ran and the post-present `Signal(&after)`
    /// failed; blocks further staging overwrites until a proven `idle()` drain.
    quarantined: AtomicBool,
    /// The title's plain present on this queue ([`PresentQueue::staging`]).
    plain: Mutex<Plain>,
}

impl Drop for PresentQueue {
    fn drop(&mut self) {
        if self.event != 0 {
            // SAFETY: event handle owned exclusively by this `PresentQueue`.
            let _ = unsafe { CloseHandle(HANDLE(self.event as *mut c_void)) };
        }
    }
}

/// The picture of the next plain present, matching the swap chain's buffers
/// `(width, height, format)`, and the lists that copy it into them.
#[derive(Default)]
struct Plain {
    staging: Option<(ID3D12Resource, (u64, u32, i32))>,
    /// Stagings of an earlier size, until a proven [`PresentQueue::idle`].
    old: Vec<ID3D12Resource>,
    /// Copy lists on this queue, each with the value of `after` behind its present.
    lists: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, u64)>,
    /// Submitted lists whose post-present `Signal(&after)` failed; held alive
    /// and never reused until a proven [`PresentQueue::idle`] drain.
    quarantined_lists: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    /// Staging surfaces associated with a failed post-present `Signal(&after)`;
    /// held alive and never overwritten until a proven [`PresentQueue::idle`] drain.
    quarantined_staging: Vec<ID3D12Resource>,
}

/// Values of a fence signalled on one queue and waited for on the other.
/// A value counts only once its signal was actually sent.
#[derive(Default)]
struct Signals(Mutex<u64>);

impl Signals {
    fn signal(
        &self,
        signal: impl FnOnce(u64) -> windows::core::Result<()>,
    ) -> windows::core::Result<u64> {
        let mut sent = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let value = *sent + 1;
        signal(value)?;
        *sent = value;
        Ok(value)
    }

    fn sent(&self) -> u64 {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Serializes presents on `PresentQueue` so the `after` fence value recorded on
/// each copy list strictly matches the value signalled behind its `Present()`.
#[derive(Default)]
struct Presents {
    sent: Signals,
    turn: Mutex<()>,
}

struct PresentTurn<'a> {
    presents: &'a Presents,
    _held: MutexGuard<'a, ()>,
}

impl Presents {
    fn turn(&self) -> PresentTurn<'_> {
        PresentTurn {
            presents: self,
            _held: self.turn.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    fn sent(&self) -> u64 {
        self.sent.sent()
    }
}

impl PresentTurn<'_> {
    fn value(&self) -> u64 {
        self.presents.sent.sent() + 1
    }

    fn signal(
        self,
        signal: impl FnOnce(u64) -> windows::core::Result<()>,
    ) -> windows::core::Result<u64> {
        self.presents.sent.signal(signal)
    }
}

// SAFETY: D3D12 queues and fences are free-threaded; the event is a Win32 handle.
unsafe impl Send for PresentQueue {}
// SAFETY: as above.
unsafe impl Sync for PresentQueue {}

/// Whether `LARP_PRESENT_QUEUE` asks for the dedicated queue: unset or empty
/// is OFF (this port is opt-in), `0`/`off`/`false`/`no` is OFF, anything else
/// (`1`, `on`, `fallback`) is ON.
fn wanted(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => false,
        Some(v)
            if v == "0"
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no") =>
        {
            false
        }
        Some(_) => true,
    }
}

fn create_queue(device: &ID3D12Device) -> windows::core::Result<ID3D12CommandQueue> {
    // SAFETY: plain D3D12 object creation.
    unsafe {
        device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                ..Default::default()
            })
            .or_else(|e| {
                // A device may refuse the high priority; the queue type is what matters.
                tracing::warn!(error = %e, "presents: high-priority PresentQueue refused; trying normal priority");
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
            })
    }
}

fn create_queue_objects(device: &ID3D12Device) -> windows::core::Result<PresentQueue> {
    // SAFETY: plain D3D12 object and Win32 event creation.
    unsafe {
        let queue = create_queue(device)?;
        let behind: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let after: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let idle: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        Ok(PresentQueue {
            queue,
            behind,
            behind_sent: Signals::default(),
            after,
            after_sent: Presents::default(),
            idle,
            idle_sent: AtomicU64::new(0),
            event: event.0 as usize,
            quarantined: AtomicBool::new(false),
            plain: Mutex::new(Plain::default()),
        })
    }
}

/// Makes a dedicated queue for the swap chain when asked for. The caller uses
/// the graphics queue when this is `None`: disabled, or the device refused it.
pub(crate) fn create(device: &ID3D12Device) -> Option<Arc<PresentQueue>> {
    static LOGGED: OnceLock<()> = OnceLock::new();
    let value = std::env::var("LARP_PRESENT_QUEUE").ok();
    if !wanted(value.as_deref()) {
        LOGGED.get_or_init(|| {
            tracing::info!(
                requested = value.as_deref().unwrap_or("auto"),
                "presents: on the graphics queue (LARP_PRESENT_QUEUE is off)"
            );
        });
        return None;
    }
    match create_queue_objects(device) {
        Ok(made) => {
            LOGGED.get_or_init(|| {
                tracing::info!(
                    "presents: dedicated high-priority PresentQueue active (LARP_PRESENT_QUEUE)"
                )
            });
            Some(Arc::new(made))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "presents: dedicated PresentQueue unavailable; falling back to graphics-owned swap chain"
            );
            None
        }
    }
}

impl PresentQueue {
    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    pub(crate) fn is_quarantined(&self) -> bool {
        self.quarantined.load(Acquire)
    }

    fn behind(&self, graphics: &ID3D12CommandQueue) -> bool {
        let waited = self
            .behind_sent
            // SAFETY: live queue and fence.
            .signal(|value| unsafe { graphics.Signal(&self.behind, value) })
            // SAFETY: our queue and fence; the signal was sent above.
            .and_then(|value| unsafe { self.queue.Wait(&self.behind, value) });
        if let Err(e) = &waited {
            tracing::warn!(error = %e, "presents: PresentQueue wait behind graphics queue failed");
        }
        waited.is_ok()
    }

    pub(crate) fn present(&self) -> Present<'_> {
        Present {
            queue: self,
            turn: self.after_sent.turn(),
        }
    }

    /// Orders `graphics` after the last completed staging read on `PresentQueue`.
    /// Returns `false` if quarantined (unproven prior copy) or if `Wait` fails;
    /// callers MUST NOT overwrite `staging` when this returns `false`.
    pub(crate) fn before_copy(&self, graphics: &ID3D12CommandQueue) -> bool {
        if self.is_quarantined() {
            return false;
        }
        // SAFETY: our fence.
        if unsafe { self.after.GetCompletedValue() } == u64::MAX {
            return false;
        }
        let value = self.after_sent.sent();
        if value != 0 {
            // SAFETY: live queue and our fence; the signal was sent.
            if let Err(e) = unsafe { graphics.Wait(&self.after, value) } {
                tracing::warn!(error = %e, "presents: graphics queue wait for prior present failed");
                return false;
            }
        }
        true
    }

    pub(crate) fn staging(
        &self,
        device: &ID3D12Device,
        buffer: &ID3D12Resource,
    ) -> Option<ID3D12Resource> {
        if self.is_quarantined() {
            return None;
        }
        // SAFETY: live swap chain back buffer.
        let desc = unsafe { buffer.GetDesc() };
        let key = (desc.Width, desc.Height, desc.Format.0);
        let mut plain = self.plain.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((staging, made_for)) = &plain.staging
            && *made_for == key
        {
            return Some(staging.clone());
        }
        let desc = D3D12_RESOURCE_DESC {
            Alignment: 0,
            Flags: desc.Flags | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..desc
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain texture creation on a DEFAULT heap.
        let created = unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_PRESENT,
                None,
                &mut made,
            )
        };
        match (created, made) {
            (Ok(()), Some(made)) => {
                crate::hostmem::committed(crate::hostmem::Pool::Textures, &heap, &made);
                if let Some((earlier, _)) = plain.staging.replace((made.clone(), key)) {
                    plain.old.push(earlier);
                }
                Some(made)
            }
            (created, _) => {
                tracing::warn!(
                    error = ?created.err(),
                    "presents: could not create plain-present staging texture"
                );
                None
            }
        }
    }

    /// Drains all prior submissions on `PresentQueue` and returns an explicit
    /// [`DrainOutcome`]. Retains `old` and quarantined resources on timeout.
    pub(crate) fn idle(&self) -> DrainOutcome {
        // SAFETY: our fence; check for device removal before signalling.
        if unsafe { self.idle.GetCompletedValue() } == u64::MAX {
            return DrainOutcome::DeviceRemoved;
        }
        let value = self.idle_sent.fetch_add(1, Relaxed) + 1;
        let event = HANDLE(self.event as *mut c_void);
        // SAFETY: our queue, fence, and auto-reset event with a bounded wait.
        let (signalled, completed) = unsafe {
            let signalled = self.queue.Signal(&self.idle, value).is_ok();
            if signalled {
                let cur = self.idle.GetCompletedValue();
                if cur != u64::MAX
                    && cur < value
                    && self.idle.SetEventOnCompletion(value, event).is_ok()
                {
                    WaitForSingleObject(event, 2000);
                }
            }
            (signalled, self.idle.GetCompletedValue())
        };
        let outcome = classify_drain(signalled, completed, value);
        match outcome {
            DrainOutcome::Drained => {
                let mut plain = self.plain.lock().unwrap_or_else(|e| e.into_inner());
                plain.old.clear();
                plain.quarantined_lists.clear();
                plain.quarantined_staging.clear();
                self.quarantined.store(false, Release);
            }
            DrainOutcome::TimedOut => {
                tracing::warn!(
                    signalled,
                    completed,
                    value,
                    "presents: PresentQueue idle timed out; retaining prior staging and quarantined resources"
                );
            }
            DrainOutcome::DeviceRemoved => {
                tracing::warn!(
                    signalled,
                    value,
                    "presents: PresentQueue observed D3D12 device removal (GetCompletedValue == u64::MAX)"
                );
            }
        }
        outcome
    }

    fn quarantine_untracked_present(&self, attempted_value: u64) {
        self.quarantined.store(true, Release);
        let mut plain = self.plain.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < plain.lists.len() {
            if plain.lists[i].2 >= attempted_value {
                let (alloc, list, _) = plain.lists.swap_remove(i);
                plain.quarantined_lists.push((alloc, list));
            } else {
                i += 1;
            }
        }
        if let Some((staging, _)) = plain.staging.take() {
            plain.quarantined_staging.push(staging);
        }
    }
}

pub(crate) struct Present<'a> {
    queue: &'a PresentQueue,
    turn: PresentTurn<'a>,
}

impl Present<'_> {
    pub(crate) fn copy_to_back(
        &self,
        device: &ID3D12Device,
        graphics: &ID3D12CommandQueue,
        buffer: &ID3D12Resource,
        staging: &ID3D12Resource,
    ) -> bool {
        if self.queue.is_quarantined() {
            return false;
        }
        // SAFETY: our fence.
        let done = unsafe { self.queue.after.GetCompletedValue() };
        if done == u64::MAX {
            return false;
        }
        if !self.queue.behind(graphics) {
            return false;
        }
        let value = self.turn.value();
        let mut plain = self.queue.plain.lock().unwrap_or_else(|e| e.into_inner());
        let new = || {
            // SAFETY: plain allocator/list creation.
            let made = unsafe {
                (|| -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, u64)> {
                    let allocator: ID3D12CommandAllocator =
                        device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                    list.Close()?;
                    Ok((allocator, list, 0))
                })()
            };
            made.inspect_err(|e| tracing::warn!(error = %e, "presents: copy list creation failed"))
                .ok()
        };
        let Some(index) = free_or_new(&mut plain.lists, done, |l| &mut l.2, new) else {
            return false;
        };
        let (allocator, list, _) = &mut plain.lists[index];
        // SAFETY: the list is idle; staging and buffer rest in the PRESENT
        // state. Cast `list` to `ID3D12CommandList` BEFORE
        // `ExecuteCommandLists` so any error returned here is guaranteed to
        // happen before submission.
        let prepared: windows::core::Result<ID3D12CommandList> = unsafe {
            (|| {
                allocator.Reset()?;
                list.Reset(&*allocator, None)?;
                list.ResourceBarrier(&[
                    crate::host::transition(
                        staging,
                        D3D12_RESOURCE_STATE_PRESENT,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                    crate::host::transition(
                        buffer,
                        D3D12_RESOURCE_STATE_PRESENT,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ),
                ]);
                list.CopyResource(buffer, staging);
                list.ResourceBarrier(&[
                    crate::host::transition(
                        staging,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_PRESENT,
                    ),
                    crate::host::transition(
                        buffer,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_PRESENT,
                    ),
                ]);
                list.Close()?;
                list.cast()
            })()
        };
        let tried = match prepared {
            Ok(cmd) => {
                // SAFETY: a closed, validated command list submitted on its queue.
                unsafe { self.queue.queue.ExecuteCommandLists(&[Some(cmd)]) };
                Tried::Sent(value)
            }
            Err(e) => {
                tracing::warn!(error = %e, "presents: staging->backbuffer copy failed before execute");
                Tried::Unsent
            }
        };
        settle(&mut plain.lists, index, tried, |l| &mut l.2);
        tried == Tried::Sent(value)
    }

    /// Runs `call` (the swap chain's `Present`) while this turn is held, so the
    /// `after` value behind it matches the copy list's.
    pub(crate) fn present_swap_chain<R>(&self, call: impl FnOnce() -> R) -> R {
        call()
    }

    pub(crate) fn presented(self) {
        let Present { queue, turn } = self;
        let attempted = turn.value();
        // SAFETY: our queue and fence.
        if let Err(e) = turn.signal(|value| unsafe { queue.queue.Signal(&queue.after, value) }) {
            tracing::warn!(
                error = %e,
                attempted,
                "presents: post-present fence signal failed; quarantining staging and copy list until a proven drain"
            );
            queue.quarantine_untracked_present(attempted);
        }
    }
}

/// Present HRESULTs, as bit patterns (upstream `present_recovery.cpp:10-15`
/// names them the same way): the `windows` crate has the `DXGI_ERROR_*`
/// ones but not the `DXGI_STATUS_*` success codes, so all are named here.
const DXGI_STATUS_MODE_CHANGED: i32 = 0x087A0002u32 as i32;
const DXGI_STATUS_MODE_CHANGE_IN_PROGRESS: i32 = 0x087A0003u32 as i32;
const DXGI_ERROR_WAS_STILL_DRAWING: i32 = 0x887A000Au32 as i32;
const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A0005u32 as i32;
const DXGI_ERROR_DEVICE_RESET: i32 = 0x887A0007u32 as i32;
const DXGI_ERROR_MODE_CHANGE_IN_PROGRESS: i32 = 0x887A0025u32 as i32;
const DXGI_ERROR_ACCESS_LOST: i32 = 0x887A0026u32 as i32;
const DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: i32 = 0x887A0022u32 as i32;

/// What to do about a swap chain `Present` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentOutcome {
    /// The output took the frame, or the result is a success status.
    Shown,
    /// Try the same present again after a short pause.
    Retry,
    /// Leave exclusive fullscreen, then try again.
    LeaveExclusiveAndRetry,
    /// The swap chain cannot present any more: make it again.
    Recreate,
    /// The device is gone (removed or reset): fatal, and reported.
    DeviceRemoved,
    /// Any other failure: the frame is dropped, as before.
    Failed,
}

/// How many times a present a retry can fix is tried again: as upstream
/// (`present_recovery.h:30`, `kPresentRecoveryRetries`).
pub(crate) const PRESENT_RETRIES: u32 = 3;

/// The pause before a retried present: upstream waits 2 ms for a mode change
/// still in progress (`d3d12_xs_shim.cpp:20092`).
pub(crate) const PRESENT_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

/// The action for a `Present` result. Success codes (a positive HRESULT)
/// are not errors: `DXGI_STATUS_OCCLUDED` means the window is not shown and
/// the present is held, and `DXGI_STATUS_MODE_CHANGE_IN_PROGRESS` is a
/// status too. Anything a retry cannot fix stays fatal or is dropped as
/// before, so no result can turn into an endless retry.
pub(crate) fn present_outcome(result: i32) -> PresentOutcome {
    if result >= 0 {
        return match result {
            // The mode changed: the chain was made for the old one.
            DXGI_STATUS_MODE_CHANGED => PresentOutcome::Recreate,
            // In progress: it may be over by the next try.
            DXGI_STATUS_MODE_CHANGE_IN_PROGRESS => PresentOutcome::Retry,
            _ => PresentOutcome::Shown,
        };
    }
    match result {
        // The card was still drawing, or a mode change was in progress: the
        // output was busy, not broken (upstream `present_recovery.cpp:24-25`).
        DXGI_ERROR_WAS_STILL_DRAWING | DXGI_ERROR_MODE_CHANGE_IN_PROGRESS => PresentOutcome::Retry,
        // A lost output or one not available: leave exclusive fullscreen and
        // try again (upstream `present_recovery.cpp:21-23`).
        DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
            PresentOutcome::LeaveExclusiveAndRetry
        }
        // Fatal, and reported: never retried (upstream `present_recovery.cpp:26-27`
        // classifies them as none, and the caller marks the device removed).
        DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET => PresentOutcome::DeviceRemoved,
        _ => PresentOutcome::Failed,
    }
}

/// What is left to do once [`PRESENT_RETRIES`] are spent: a still-lost
/// output is worth making the swap chain again, while a still-busy one is
/// given up on (the frame is dropped, as before); nothing else changes.
pub(crate) fn after_retries(outcome: PresentOutcome) -> PresentOutcome {
    match outcome {
        PresentOutcome::LeaveExclusiveAndRetry => PresentOutcome::Recreate,
        PresentOutcome::Retry => PresentOutcome::Failed,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_recovery_retries_what_it_can_and_reports_what_it_cannot() {
        // Success, including the status codes Present returns when the
        // output is not ready: nothing to recover.
        assert_eq!(present_outcome(0), PresentOutcome::Shown);
        assert_eq!(present_outcome(0x087A0001u32 as i32), PresentOutcome::Shown); // DXGI_STATUS_OCCLUDED
        // A mode change: one still in progress is retried, a changed mode
        // needs the swap chain made again.
        assert_eq!(present_outcome(0x087A0003u32 as i32), PresentOutcome::Retry); // DXGI_STATUS_MODE_CHANGE_IN_PROGRESS
        assert_eq!(present_outcome(0x087A0002u32 as i32), PresentOutcome::Recreate); // DXGI_STATUS_MODE_CHANGED
        assert_eq!(present_outcome(0x887A0025u32 as i32), PresentOutcome::Retry); // DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
        // A card still drawing is not an error: try again.
        assert_eq!(present_outcome(0x887A000Au32 as i32), PresentOutcome::Retry); // DXGI_ERROR_WAS_STILL_DRAWING
        // A lost or unavailable output: leave exclusive fullscreen and retry.
        assert_eq!(present_outcome(0x887A0026u32 as i32), PresentOutcome::LeaveExclusiveAndRetry); // DXGI_ERROR_ACCESS_LOST
        assert_eq!(
            present_outcome(0x887A0022u32 as i32),
            PresentOutcome::LeaveExclusiveAndRetry
        ); // DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        // A removed or reset device is fatal, and reported.
        assert_eq!(present_outcome(0x887A0005u32 as i32), PresentOutcome::DeviceRemoved); // DXGI_ERROR_DEVICE_REMOVED
        assert_eq!(present_outcome(0x887A0007u32 as i32), PresentOutcome::DeviceRemoved); // DXGI_ERROR_DEVICE_RESET
        // Anything else: as before, the frame is dropped.
        assert_eq!(present_outcome(0x80004005u32 as i32), PresentOutcome::Failed); // E_FAIL
        assert_eq!(present_outcome(0x887A0001u32 as i32), PresentOutcome::Failed); // DXGI_ERROR_INVALID_CALL
        // After the bounded retries: a still-lost output is worth a new swap
        // chain; a still-busy one is dropped, as before.
        assert_eq!(
            after_retries(PresentOutcome::LeaveExclusiveAndRetry),
            PresentOutcome::Recreate
        );
        assert_eq!(after_retries(PresentOutcome::Retry), PresentOutcome::Failed);
        assert_eq!(after_retries(PresentOutcome::Shown), PresentOutcome::Shown);
        assert_eq!(
            after_retries(PresentOutcome::DeviceRemoved),
            PresentOutcome::DeviceRemoved
        );
    }

    #[test]
    fn a_present_goes_to_the_dedicated_queue_only_when_it_owns_the_swap_chain() {
        // The queue exists: a plain present runs there.
        assert_eq!(route(true, false, false), Route::Dedicated);
        // No queue: graphics, always.
        assert_eq!(
            route(false, false, false),
            Route::Graphics(GraphicsWhy::NoQueue)
        );
        // FG and Frame Warp keep their graphics-queue evaluation order.
        assert_eq!(
            route(true, true, false),
            Route::Graphics(GraphicsWhy::FrameGeneration)
        );
        assert_eq!(
            route(true, false, true),
            Route::Graphics(GraphicsWhy::FrameWarp)
        );
        assert_eq!(
            route(true, true, true),
            Route::Graphics(GraphicsWhy::FrameGeneration)
        );
        assert_eq!(
            route(false, true, true),
            Route::Graphics(GraphicsWhy::NoQueue)
        );
        // Ownership and routing agree.
        assert!(can_own(false, false));
        assert!(!can_own(true, false));
        assert!(!can_own(false, true));
        assert!(!can_own(true, true));
    }

    #[test]
    fn the_present_queue_is_off_unless_asked_for() {
        for (value, on) in [
            (None, false),
            (Some(""), false),
            (Some(" "), false),
            (Some("0"), false),
            (Some(" 0 "), false),
            (Some("off"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("1"), true),
            (Some("on"), true),
            (Some("fallback"), true),
        ] {
            assert_eq!(wanted(value), on, "{value:?}");
        }
    }

    #[test]
    fn drain_classification_treats_u64_max_as_device_removed_never_drained() {
        assert_eq!(classify_drain(true, 6, 7), DrainOutcome::TimedOut);
        assert_eq!(classify_drain(true, 0, 1), DrainOutcome::TimedOut);
        assert_eq!(classify_drain(true, 7, 7), DrainOutcome::Drained);
        assert_eq!(classify_drain(true, 9, 7), DrainOutcome::Drained);
        assert_eq!(
            classify_drain(true, u64::MAX, 7),
            DrainOutcome::DeviceRemoved
        );
        assert_eq!(classify_drain(false, 7, 7), DrainOutcome::TimedOut);
        assert_eq!(
            classify_drain(false, u64::MAX, 7),
            DrainOutcome::DeviceRemoved
        );
        assert_eq!(
            DrainOutcome::Drained.combine(DrainOutcome::TimedOut),
            DrainOutcome::TimedOut
        );
        assert_eq!(
            DrainOutcome::TimedOut.combine(DrainOutcome::DeviceRemoved),
            DrainOutcome::DeviceRemoved
        );
    }

    #[test]
    fn a_value_whose_signal_failed_is_never_waited_for() {
        use windows::Win32::Foundation::E_FAIL;
        let signals = Signals::default();
        assert_eq!(signals.signal(|_| Ok(())).ok(), Some(1));
        assert!(signals.signal(|_| Err(E_FAIL.into())).is_err());
        assert_eq!(signals.sent(), 1);
        assert_eq!(signals.signal(|_| Ok(())).ok(), Some(2));
    }

    #[test]
    fn presents_on_two_threads_signal_the_values_their_lists_were_given() {
        let presents = Presents::default();
        let given = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    for _ in 0..200 {
                        let turn = presents.turn();
                        let value = turn.value();
                        std::thread::sleep(std::time::Duration::from_micros(50));
                        let sent = turn.signal(|_| Ok(())).expect("sent");
                        given.lock().unwrap().push((value, sent));
                    }
                });
            }
        });
        let given = given.into_inner().unwrap();
        let wrong: Vec<_> = given.iter().filter(|(value, sent)| value != sent).collect();
        assert!(
            wrong.is_empty(),
            "{} of {} presents signalled another value than their list's, (list, signal): {:?}",
            wrong.len(),
            given.len(),
            &wrong[..wrong.len().min(4)]
        );
        let mut values: Vec<u64> = given.iter().map(|g| g.0).collect();
        values.sort_unstable();
        values.dedup();
        assert_eq!(values.len(), given.len(), "two lists were given one value");
        assert_eq!(presents.sent(), 400);
    }
}
