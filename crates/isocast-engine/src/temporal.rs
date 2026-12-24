//! Opt-in per-source temporal frame ring buffer and per-item temporal playback
//! (`delay_ms`, `freeze`, `speed`).
//!
//! Safety invariant: this buffer lives strictly inside the compositor. ISO
//! writers never read from it, and sources with `history_frames == 0` (the
//! default) allocate zero slots and zero extra VRAM. Once filled, slots are
//! recycled in place with zero per-frame allocations. Runtime VRAM usage is
//! strictly bounded by [`MAX_RING_BYTES_PER_SOURCE`] (1 GiB) and
//! [`MAX_TOTAL_RING_BYTES`] (2 GiB), and GPU texture allocation is wrapped in
//! an `OutOfMemory` error scope so allocation failure degrades cleanly without
//! panicking.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use isocast_protocol::{ItemTemporal, MAX_HISTORY_FRAMES, MAX_TOTAL_HISTORY_FRAMES};

use crate::Time;
use crate::gpu::{Gpu, GpuFrame, GpuPixels};
use crate::render::{Layer, Renderer};
use crate::scene::canvas_texture;

/// Maximum temporal ring buffer VRAM allocated for a single video source
/// (1 GiB: ~129 frames at 1080p or ~32 frames at 4K `Bgra8Unorm`).
pub const MAX_RING_BYTES_PER_SOURCE: usize = 1024 * 1024 * 1024;

/// Maximum combined temporal ring buffer VRAM across all opted-in video
/// sources (2 GiB total).
pub const MAX_TOTAL_RING_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Shared byte budget across all temporal ring buffers and frozen `deep_copy`
/// snapshots in a process (or an isolated test instance).
pub(crate) struct TemporalByteBudget {
    used: AtomicUsize,
    limit: usize,
}

impl TemporalByteBudget {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limit,
        })
    }

    /// Process-wide 2 GiB budget shared across every [`TemporalRings::new`].
    pub(crate) fn global() -> Arc<Self> {
        static GLOBAL: LazyLock<Arc<TemporalByteBudget>> =
            LazyLock::new(|| TemporalByteBudget::new(MAX_TOTAL_RING_BYTES));
        GLOBAL.clone()
    }

    fn try_reserve(self: &Arc<Self>, bytes: usize) -> Option<BudgetLease> {
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(bytes).filter(|&next| next <= self.limit)?;
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return Some(BudgetLease {
                        budget: self.clone(),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(test)]
    fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

struct BudgetLease {
    budget: Arc<TemporalByteBudget>,
    bytes: usize,
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Bytes per pixel for compositor ring textures (`Bgra8Unorm` / `Rgba8Unorm`).
const RING_BYTES_PER_PIXEL: usize = 4;

/// Sub-millisecond tolerance for sample-and-hold lookups so integer nanosecond
/// rounding (e.g. `1_000_000_000 / 60`) never drops a half-speed frame boundary
/// backward by 1 ns. Still 20x smaller than half a frame period at 240 fps.
const HOLD_EPSILON_NS: i64 = 100_000;

/// Exact byte size of one 4-byte-per-pixel compositor ring texture slot
/// (`width * height * 4`), returning `None` when either dimension is zero or
/// multiplication overflows `usize`.
pub fn bytes_per_slot(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(RING_BYTES_PER_PIXEL)
}

/// Maximum slot count for a single source at `size` (`width x height`),
/// capped by `MAX_HISTORY_FRAMES` and `max_bytes_per_source`. Returns `0` on
/// zero or overflowing dimensions.
pub fn clamp_source_byte_capacity(
    requested_frames: u32,
    size: (u32, u32),
    max_bytes_per_source: usize,
) -> usize {
    let Some(slot_bytes) = bytes_per_slot(size.0, size.1) else {
        return 0;
    };
    let by_frames = (requested_frames as usize).min(MAX_HISTORY_FRAMES as usize);
    let by_bytes = max_bytes_per_source / slot_bytes;
    by_frames.min(by_bytes)
}

/// Compute effective per-source ring capacities across all sized active
/// sources so that:
/// 1. Each source fits within its requested frames, `MAX_HISTORY_FRAMES`, and
///    `max_bytes_per_source`.
/// 2. Combined bytes across all sources fit within `max_total_bytes`
///    (scaling proportionally when aggregate demand exceeds `max_total_bytes`).
pub fn clamp_ring_byte_budgets(
    requested: &[(Arc<str>, u32, (u32, u32))],
    max_bytes_per_source: usize,
    max_total_bytes: usize,
) -> HashMap<Arc<str>, usize> {
    let mut per_source: Vec<(&Arc<str>, usize, usize, usize)> = Vec::with_capacity(requested.len());
    let mut total_demand: u128 = 0;

    for (id, frames, size) in requested {
        let Some(slot_bytes) = bytes_per_slot(size.0, size.1) else {
            per_source.push((id, 0, 0, 0));
            continue;
        };
        let cap = clamp_source_byte_capacity(*frames, *size, max_bytes_per_source);
        let demand = cap.saturating_mul(slot_bytes);
        total_demand = total_demand.saturating_add(demand as u128);
        per_source.push((id, cap, slot_bytes, demand));
    }

    let mut out = HashMap::with_capacity(requested.len());
    let total_limit = max_total_bytes as u128;
    if total_demand <= total_limit || total_demand == 0 {
        for (id, cap, _, _) in per_source {
            out.insert(id.clone(), cap);
        }
        return out;
    }

    for (id, cap, slot_bytes, demand) in per_source {
        if cap == 0 || slot_bytes == 0 || demand == 0 {
            out.insert(id.clone(), 0);
            continue;
        }
        let byte_share = ((demand as u128) * total_limit / total_demand) as usize;
        let scaled = (byte_share / slot_bytes).min(cap);
        out.insert(id.clone(), scaled);
    }
    out
}

struct Slot<T> {
    at: Time,
    value: T,
}

/// Bounded, pre-allocated ring buffer of timestamped frames.
///
/// When `capacity == 0`, the ring is completely dormant: zero heap or slot
/// allocations are performed, and `push` / `write_slot` are no-ops.
pub struct TemporalRing<T> {
    slots: Vec<Option<Slot<T>>>,
    capacity: usize,
    /// Next write index in `0..capacity`.
    head: usize,
    /// Number of valid entries currently stored (`<= capacity`).
    len: usize,
}

impl<T> TemporalRing<T> {
    /// Create a ring buffer holding at most `capacity` frames (clamped to
    /// [`MAX_HISTORY_FRAMES`]). Passing `0` allocates nothing.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.min(MAX_HISTORY_FRAMES as usize);
        let mut slots = Vec::new();
        if capacity > 0 {
            slots.reserve_exact(capacity);
            slots.resize_with(capacity, || None);
        }
        Self {
            slots,
            capacity,
            head: 0,
            len: 0,
        }
    }

    /// Maximum number of frames this ring can hold (0 when dormant).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of frames currently buffered (`<= capacity`).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the ring currently holds no frames.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of backing slot entries allocated in the ring (`0` when disabled).
    pub fn allocated_slots(&self) -> usize {
        self.slots.len()
    }

    /// Drop all buffered frames while keeping the pre-allocated slot storage.
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.head = 0;
        self.len = 0;
    }

    /// Drop and return the oldest buffered frame, if any.
    pub fn pop_oldest(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let idx = self.slot_index(0);
        let evicted = self.slots[idx].take().map(|s| s.value);
        self.len -= 1;
        evicted
    }

    /// Drop and return the newest buffered frame, if any.
    pub fn pop_latest(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let idx = self.slot_index(self.len - 1);
        let evicted = self.slots[idx].take().map(|s| s.value);
        self.head = idx;
        self.len -= 1;
        evicted
    }

    /// Resize the ring capacity (clamped to [`MAX_HISTORY_FRAMES`]), keeping
    /// the newest frames in chronological order and dropping oldest surplus
    /// slots immediately.
    pub fn resize(&mut self, new_capacity: usize) {
        let new_capacity = new_capacity.min(MAX_HISTORY_FRAMES as usize);
        if new_capacity == self.capacity {
            return;
        }
        if new_capacity == 0 {
            self.slots.clear();
            self.slots.shrink_to_fit();
            self.capacity = 0;
            self.head = 0;
            self.len = 0;
            return;
        }
        let keep = self.len.min(new_capacity);
        let drop_oldest = self.len - keep;
        let mut new_slots = Vec::with_capacity(new_capacity);
        for logical in drop_oldest..self.len {
            let idx = self.slot_index(logical);
            new_slots.push(self.slots[idx].take());
        }
        new_slots.resize_with(new_capacity, || None);
        self.slots = new_slots;
        self.capacity = new_capacity;
        self.len = keep;
        self.head = keep % new_capacity;
    }

    /// Iterate over buffered values from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len).filter_map(|i| self.get_logical(i).map(|s| &s.value))
    }

    /// Push `value` at `at`, overwriting and returning the oldest entry once
    /// full. Performs zero allocations once created (and is a no-op when
    /// `capacity == 0`).
    pub fn push(&mut self, at: Time, value: T) -> Option<T> {
        if self.capacity == 0 {
            return None;
        }
        let evicted = self.slots[self.head]
            .replace(Slot { at, value })
            .map(|s| s.value);
        self.head = (self.head + 1) % self.capacity;
        if evicted.is_none() {
            self.len += 1;
        }
        evicted
    }

    /// Write into the next ring slot in place, handing any evicted `T` back to
    /// `build` so callers can recycle GPU textures or `Picture` buffers with
    /// zero per-frame allocations once filled.
    ///
    /// Returns `Ok(true)` if a slot was written, or `Ok(false)` when dormant
    /// (`capacity == 0`). If `build` returns `Err`, the ring's invariants stay
    /// intact (the evicted slot is gone and `len` reflects the remaining items).
    pub fn write_slot<E>(
        &mut self,
        at: Time,
        build: impl FnOnce(Option<T>) -> Result<T, E>,
    ) -> Result<bool, E> {
        if self.capacity == 0 {
            return Ok(false);
        }
        let recycled = self.slots[self.head].take().map(|s| s.value);
        if recycled.is_some() {
            self.len -= 1;
        }
        let value = build(recycled)?;
        self.slots[self.head] = Some(Slot { at, value });
        self.head = (self.head + 1) % self.capacity;
        self.len += 1;
        Ok(true)
    }

    /// Index into `self.slots` for the `logical`-th oldest frame (`0..self.len`).
    #[inline]
    fn slot_index(&self, logical: usize) -> usize {
        let start = (self.head + self.capacity - self.len) % self.capacity;
        (start + logical) % self.capacity
    }

    #[inline]
    fn get_logical(&self, logical: usize) -> Option<&Slot<T>> {
        if logical >= self.len {
            return None;
        }
        self.slots[self.slot_index(logical)].as_ref()
    }

    /// Oldest buffered frame, if any.
    pub fn oldest(&self) -> Option<(Time, &T)> {
        self.get_logical(0).map(|s| (s.at, &s.value))
    }

    /// Newest buffered frame, if any.
    pub fn latest(&self) -> Option<(Time, &T)> {
        if self.len == 0 {
            return None;
        }
        self.get_logical(self.len - 1).map(|s| (s.at, &s.value))
    }

    /// Buffered frame whose timestamp is closest to `target` (ties break toward
    /// the older frame `<= target` so queries never peek ahead). Clamps cleanly
    /// to oldest/newest when `target` is outside the buffered window.
    pub fn sample_closest(&self, target: Time) -> Option<(Time, &T)> {
        if self.len == 0 {
            return None;
        }
        let target_ns = target.as_nanos();
        // Binary search for the first logical index with `at >= target`.
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_ns = self.get_logical(mid).expect("within len").at.as_nanos();
            if mid_ns < target_ns {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let chosen = if lo == 0 {
            0
        } else if lo >= self.len {
            self.len - 1
        } else {
            let prev_ns = self.get_logical(lo - 1).expect("within len").at.as_nanos();
            let next_ns = self.get_logical(lo).expect("within len").at.as_nanos();
            let dist_prev = target_ns.abs_diff(prev_ns);
            let dist_next = next_ns.abs_diff(target_ns);
            if dist_prev <= dist_next { lo - 1 } else { lo }
        };
        self.get_logical(chosen).map(|s| (s.at, &s.value))
    }

    /// Sample-and-hold lookup: newest buffered frame captured at or before
    /// `target` (within [`HOLD_EPSILON_NS`] for integer fps rounding), falling
    /// back to the oldest buffered frame if all frames are newer.
    pub fn sample_hold(&self, target: Time) -> Option<(Time, &T)> {
        if self.len == 0 {
            return None;
        }
        let limit_ns = target.as_nanos().saturating_add(HOLD_EPSILON_NS);
        // Binary search for first logical index with `at > limit_ns`.
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_ns = self.get_logical(mid).expect("within len").at.as_nanos();
            if mid_ns <= limit_ns {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let chosen = lo.saturating_sub(1);
        self.get_logical(chosen).map(|s| (s.at, &s.value))
    }
}

/// Per-item temporal playback cursor, tracking activation time and optional
/// frozen snapshot so `freeze = true` holds the exact frame even after the
/// underlying ring buffer wraps around.
pub struct TemporalItemState<T> {
    activated_at: Time,
    settings: ItemTemporal,
    frozen: Option<(Time, T)>,
    freeze_failed: bool,
}

impl<T> TemporalItemState<T> {
    pub fn new(activated_at: Time, settings: ItemTemporal) -> Self {
        Self {
            activated_at,
            settings,
            frozen: None,
            freeze_failed: false,
        }
    }

    /// Sample the frame for `tick` according to `settings`.
    ///
    /// - If `settings` changed since the last tick, resets the playback anchor
    ///   to `tick` and clears any previous frozen snapshot.
    /// - `freeze = true` or `speed == 0.0`: captures the frame at
    ///   `(activated_at - delay_ms)` on first availability via `capture_freeze`
    ///   and holds that exact copy until settings change, so it never drifts at
    ///   1× once the ring wraps.
    /// - `speed == 1.0`: samples the closest buffered frame to `(tick - delay_ms)`.
    /// - Other `speed` (`0.0..=2.0`): advances from `(activated_at - delay_ms)`
    ///   at `speed * elapsed`, sample-and-hold, so `speed = 0.5` advances 1
    ///   source frame every 2 ticks.
    pub fn sample<'a>(
        &'a mut self,
        ring: &'a TemporalRing<T>,
        settings: ItemTemporal,
        tick: Time,
        capture_freeze: impl FnOnce(&T) -> T,
    ) -> Option<(Time, &'a T)> {
        self.try_sample(ring, settings, tick, |v| Some(capture_freeze(v)))
    }

    /// Like [`Self::sample`], but allows `capture_freeze` to fail (e.g. GPU
    /// OOM) without panicking or retrying on every subsequent tick.
    pub fn try_sample<'a>(
        &'a mut self,
        ring: &'a TemporalRing<T>,
        settings: ItemTemporal,
        tick: Time,
        capture_freeze: impl FnOnce(&T) -> Option<T>,
    ) -> Option<(Time, &'a T)> {
        let same_settings = self.settings.delay_ms == settings.delay_ms
            && self.settings.freeze == settings.freeze
            && self.settings.speed.to_bits() == settings.speed.to_bits();
        if !same_settings {
            self.activated_at = tick;
            self.settings = settings;
            self.frozen = None;
            self.freeze_failed = false;
        }
        let delay_ns = i64::from(settings.delay_ms) * 1_000_000;
        if settings.freeze || settings.speed == 0.0 {
            if self.frozen.is_none() && !self.freeze_failed {
                let target =
                    Time::from_nanos(self.activated_at.as_nanos().saturating_sub(delay_ns));
                let picked = if settings.freeze {
                    ring.sample_closest(target)
                } else {
                    ring.sample_hold(target)
                };
                if let Some((at, value)) = picked {
                    match capture_freeze(value) {
                        Some(copied) => self.frozen = Some((at, copied)),
                        None => self.freeze_failed = true,
                    }
                }
            }
            return self.frozen.as_ref().map(|(at, v)| (*at, v));
        }
        if (settings.speed - 1.0).abs() < 1e-6 {
            let target = Time::from_nanos(tick.as_nanos().saturating_sub(delay_ns));
            ring.sample_closest(target)
        } else {
            let start_ns = self.activated_at.as_nanos().saturating_sub(delay_ns);
            let elapsed_ns = tick
                .as_nanos()
                .saturating_sub(self.activated_at.as_nanos())
                .max(0);
            let advance_ns = (elapsed_ns as f64 * f64::from(settings.speed)).floor() as i64;
            let target = Time::from_nanos(start_ns.saturating_add(advance_ns));
            ring.sample_hold(target)
        }
    }
}

/// One GPU texture slot owned by a source's temporal ring (or a frozen item).
pub(crate) struct GpuRingFrame {
    pub texture: wgpu::Texture,
    pub frame: GpuFrame,
    pub group: wgpu::BindGroup,
    pub byte_size: usize,
    lease: BudgetLease,
}

impl GpuRingFrame {
    fn new(
        gpu: &Gpu,
        renderer: &Renderer,
        size: (u32, u32),
        budget: &Arc<TemporalByteBudget>,
    ) -> Result<Self, String> {
        let Some(byte_size) = bytes_per_slot(size.0, size.1) else {
            return Err(format!(
                "invalid temporal ring texture dimensions {}x{}",
                size.0, size.1
            ));
        };
        let Some(lease) = budget.try_reserve(byte_size) else {
            return Err(format!(
                "temporal byte budget exhausted ({byte_size} bytes requested, limit {} bytes)",
                budget.limit
            ));
        };
        Self::new_with_lease(gpu, renderer, size, lease)
    }

    fn new_with_lease(
        gpu: &Gpu,
        renderer: &Renderer,
        size: (u32, u32),
        lease: BudgetLease,
    ) -> Result<Self, String> {
        let byte_size = lease.bytes;
        let texture = canvas_texture(gpu, renderer.format(), size)
            .map_err(|err| format!("temporal ring texture {}x{}: {err:#}", size.0, size.1))?;
        let frame = GpuFrame {
            width: size.0,
            height: size.1,
            pixels: GpuPixels::Premultiplied(texture.clone()),
        };
        let group = renderer.frame_group(gpu, &frame);
        Ok(Self {
            texture,
            frame,
            group,
            byte_size,
            lease,
        })
    }

    /// Deep-copy this GPU slot into an independent texture charged to the same
    /// shared [`TemporalByteBudget`], so a frozen item is never overwritten when
    /// the source's ring buffer later recycles this slot.
    pub(crate) fn deep_copy(&self, gpu: &Gpu, renderer: &Renderer) -> Result<Self, String> {
        let size = (self.frame.width, self.frame.height);
        let copy = Self::new(gpu, renderer, size, &self.lease.budget)?;
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(
            self.texture.as_image_copy(),
            copy.texture.as_image_copy(),
            self.texture.size(),
        );
        gpu.queue.submit([encoder.finish()]);
        Ok(copy)
    }
}

fn encode_into_slot(
    gpu: &Gpu,
    renderer: &Renderer,
    picture: &GpuFrame,
    target: &wgpu::Texture,
    size: (u32, u32),
) {
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    if let GpuPixels::Premultiplied(src) = &picture.pixels
        && src != target
        && src.format() == target.format()
        && src.size() == target.size()
        && src.usage().contains(wgpu::TextureUsages::COPY_SRC)
    {
        encoder.copy_texture_to_texture(src.as_image_copy(), target.as_image_copy(), target.size());
    } else {
        let layer = Layer::full(picture, size.0, size.1);
        renderer.encode(
            gpu,
            &mut encoder,
            target,
            &[layer],
            size,
            wgpu::Color::TRANSPARENT,
        );
    }
    gpu.queue.submit([encoder.finish()]);
}

/// Compositor-owned GPU frame ring for one opted-in video source.
pub(crate) struct GpuTemporalRing {
    ring: TemporalRing<GpuRingFrame>,
    /// Requested frame depth after `MAX_HISTORY_FRAMES` / `MAX_TOTAL_HISTORY_FRAMES`
    /// clamping, before runtime byte-budget clamping.
    requested_capacity: usize,
    /// Last observed frame dimensions `(width, height)`, once a frame arrives.
    frame_size: Option<(u32, u32)>,
    /// Exact sum of `byte_size` across all `GpuRingFrame`s currently stored.
    allocated_bytes: usize,
    /// Current per-source byte limit (`<= max_bytes_per_source`).
    byte_budget: usize,
    /// Last clamped slot capacity already logged so warnings fire once per level.
    byte_clamp_warned: Option<usize>,
    /// True once a GPU allocation / OOM error disabled this ring.
    oom_disabled: bool,
    last_at: Option<Time>,
}

impl GpuTemporalRing {
    pub(crate) fn new(capacity: u32) -> Self {
        let requested_capacity = (capacity as usize).min(MAX_HISTORY_FRAMES as usize);
        Self {
            ring: TemporalRing::new(requested_capacity),
            requested_capacity,
            frame_size: None,
            allocated_bytes: 0,
            byte_budget: MAX_RING_BYTES_PER_SOURCE,
            byte_clamp_warned: None,
            oom_disabled: false,
            last_at: None,
        }
    }

    pub(crate) fn requested_capacity(&self) -> usize {
        self.requested_capacity
    }

    pub(crate) fn ring(&self) -> &TemporalRing<GpuRingFrame> {
        &self.ring
    }

    pub(crate) fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    fn recompute_allocated_bytes(&mut self) {
        self.allocated_bytes = self.ring.iter().map(|slot| slot.byte_size).sum();
    }

    /// Drop all buffered GPU frames immediately while keeping capacity metadata.
    pub(crate) fn clear(&mut self) {
        self.ring.clear();
        self.allocated_bytes = 0;
        self.last_at = None;
    }

    fn resize_and_recount(&mut self, new_capacity: usize) {
        self.ring.resize(new_capacity);
        self.recompute_allocated_bytes();
        if self.ring.is_empty() {
            self.last_at = None;
        }
    }

    fn pop_oldest_slot(&mut self) -> bool {
        if let Some(dropped) = self.ring.pop_oldest() {
            self.allocated_bytes = self.allocated_bytes.saturating_sub(dropped.byte_size);
            if self.ring.is_empty() {
                self.last_at = None;
            }
            true
        } else {
            false
        }
    }

    fn pop_latest_slot(&mut self) -> bool {
        if let Some(dropped) = self.ring.pop_latest() {
            self.allocated_bytes = self.allocated_bytes.saturating_sub(dropped.byte_size);
            self.last_at = self.ring.latest().map(|(at, _)| at);
            true
        } else {
            false
        }
    }

    fn disable_on_oom(&mut self, id: &str, err: &str) {
        if !self.oom_disabled {
            isocast_diagnostics::diagnostic!(
                "warn";
                "isocastd: disabling temporal ring buffer for source {id:?} after GPU allocation error: {err}"
            );
        }
        self.oom_disabled = true;
        self.ring.resize(0);
        self.allocated_bytes = 0;
        self.byte_budget = 0;
        self.last_at = None;
    }

    /// Record `picture` (at `at`) into the ring, recycling the oldest texture
    /// slot in place when `lease` is `None` (same-size reuse) or allocating a
    /// new slot backed by `lease`. Rejects non-monotonic timestamps.
    fn write_frame(
        &mut self,
        id: &str,
        gpu: &Gpu,
        renderer: &Renderer,
        picture: &GpuFrame,
        at: Time,
        lease: Option<BudgetLease>,
    ) {
        if self.oom_disabled
            || self.ring.capacity() == 0
            || self.last_at.is_some_and(|last| at <= last)
        {
            return;
        }
        let size = (picture.width, picture.height);
        let mut reused_same_size = false;
        let result = self
            .ring
            .write_slot(at, |recycled| -> Result<GpuRingFrame, String> {
                let slot = match (recycled, lease) {
                    (Some(slot), None) if (slot.frame.width, slot.frame.height) == size => {
                        reused_same_size = true;
                        slot
                    }
                    (old, Some(lease)) => {
                        drop(old);
                        GpuRingFrame::new_with_lease(gpu, renderer, size, lease)?
                    }
                    (_, None) => return Err("missing temporal budget lease".into()),
                };
                encode_into_slot(gpu, renderer, picture, &slot.texture, size);
                Ok(slot)
            });
        match result {
            Ok(true) => {
                if !reused_same_size {
                    self.recompute_allocated_bytes();
                }
                self.last_at = Some(at);
            }
            Ok(false) => {}
            Err(err) => self.disable_on_oom(id, &err),
        }
    }
}

/// Compositor-owned collection of per-source GPU temporal ring buffers,
/// enforcing both per-source ([`MAX_RING_BYTES_PER_SOURCE`]) and aggregate
/// ([`MAX_TOTAL_RING_BYTES`]) VRAM byte budgets across all active sources.
pub(crate) struct TemporalRings {
    rings: HashMap<Arc<str>, GpuTemporalRing>,
    max_bytes_per_source: usize,
    max_total_bytes: usize,
    budget: Arc<TemporalByteBudget>,
}

impl TemporalRings {
    pub(crate) fn new() -> Self {
        Self::with_shared_budget(
            MAX_RING_BYTES_PER_SOURCE,
            MAX_TOTAL_RING_BYTES,
            TemporalByteBudget::global(),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_byte_limits(max_bytes_per_source: usize, max_total_bytes: usize) -> Self {
        Self::with_shared_budget(
            max_bytes_per_source,
            max_total_bytes,
            TemporalByteBudget::new(max_total_bytes),
        )
    }

    fn with_shared_budget(
        max_bytes_per_source: usize,
        max_total_bytes: usize,
        budget: Arc<TemporalByteBudget>,
    ) -> Self {
        Self {
            rings: HashMap::new(),
            max_bytes_per_source,
            max_total_bytes,
            budget,
        }
    }

    pub(crate) fn contains_key(&self, id: &Arc<str>) -> bool {
        self.rings.contains_key(id)
    }

    pub(crate) fn get(&self, id: &Arc<str>) -> Option<&GpuTemporalRing> {
        self.rings.get(id)
    }

    pub(crate) fn total_allocated_bytes(&self) -> usize {
        self.rings
            .values()
            .map(GpuTemporalRing::allocated_bytes)
            .sum()
    }

    /// Forget every source's frames, keeping the rings.
    pub(crate) fn clear(&mut self) {
        for ring in self.rings.values_mut() {
            ring.clear();
        }
    }

    pub(crate) fn clear_source(&mut self, id: &Arc<str>) {
        if let Some(ring) = self.rings.get_mut(id) {
            ring.clear();
        }
    }

    /// Synchronize active rings with the newly adopted setup: drop removed or
    /// changed-slot sources immediately, create rings for newly opted-in
    /// sources, and rebalance byte budgets across all sized rings.
    pub(crate) fn sync_sources(
        &mut self,
        requested: &[(Arc<str>, u32)],
        slot_unchanged: &HashMap<Arc<str>, bool>,
    ) {
        let active_rings = clamp_ring_budgets(requested, TOTAL_RING_BUDGET);
        self.rings.retain(|id, _| {
            slot_unchanged.get(id).copied().unwrap_or(false) && active_rings.contains_key(id)
        });
        for (id, depth) in active_rings {
            let new_req = (depth as usize).min(MAX_HISTORY_FRAMES as usize);
            match self.rings.get_mut(&id) {
                Some(ring) => {
                    let changed = ring.requested_capacity() != new_req || ring.oom_disabled;
                    ring.requested_capacity = new_req;
                    ring.oom_disabled = false;
                    if changed {
                        ring.byte_clamp_warned = None;
                        if ring.frame_size.is_none() {
                            ring.resize_and_recount(new_req);
                        }
                    }
                }
                None => {
                    self.rings.insert(id, GpuTemporalRing::new(depth));
                }
            }
        }
        self.rebalance_byte_budgets();
    }

    /// Recompute byte-bounded capacities for all active rings with known frame
    /// dimensions, shrinking rings (dropping oldest slots immediately) when
    /// needed and emitting a one-time warning per clamp level. OOM-disabled
    /// rings stay counted in demand so siblings do not expand into exhausted
    /// GPU memory.
    pub(crate) fn rebalance_byte_budgets(&mut self) {
        let mut sized: Vec<(Arc<str>, u32, (u32, u32))> = self
            .rings
            .iter()
            .filter_map(|(id, ring)| {
                let size = ring.frame_size?;
                Some((id.clone(), ring.requested_capacity as u32, size))
            })
            .collect();
        sized.sort_by(|a, b| a.0.cmp(&b.0));

        let budgets =
            clamp_ring_byte_budgets(&sized, self.max_bytes_per_source, self.max_total_bytes);

        for (id, _, size) in sized {
            let Some(ring) = self.rings.get_mut(&id) else {
                continue;
            };
            if ring.oom_disabled {
                continue;
            }
            let new_cap = budgets.get(&id).copied().unwrap_or(0);
            let slot_bytes = bytes_per_slot(size.0, size.1).unwrap_or(0);
            ring.byte_budget = new_cap
                .saturating_mul(slot_bytes)
                .min(self.max_bytes_per_source);
            if new_cap < ring.requested_capacity && ring.byte_clamp_warned != Some(new_cap) {
                ring.byte_clamp_warned = Some(new_cap);
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "isocastd: temporal ring buffer for source {:?} clamped from {} to {new_cap} frames ({}x{}, byte budget {} MiB/source, {} MiB total)",
                    id,
                    ring.requested_capacity,
                    size.0,
                    size.1,
                    self.max_bytes_per_source / (1024 * 1024),
                    self.max_total_bytes / (1024 * 1024),
                );
            }
            ring.resize_and_recount(new_cap);
            while ring.allocated_bytes > ring.byte_budget && ring.pop_oldest_slot() {}
        }
    }

    fn evict_victim(&self) -> Option<Arc<str>> {
        self.rings
            .iter()
            .filter(|(_, r)| !r.ring.is_empty())
            .max_by(|(a_id, a), (b_id, b)| {
                let a_over = a.allocated_bytes().saturating_sub(a.byte_budget);
                let b_over = b.allocated_bytes().saturating_sub(b.byte_budget);
                a_over
                    .cmp(&b_over)
                    .then_with(|| a.allocated_bytes().cmp(&b.allocated_bytes()))
                    .then_with(|| a_id.cmp(b_id))
            })
            .map(|(k, _)| k.clone())
    }

    /// Push `picture` (at `at`) into source `id`'s ring while strictly
    /// enforcing per-source, per-compositor, and shared process-wide VRAM byte
    /// budgets and catching `wgpu` `OutOfMemory` errors cleanly.
    pub(crate) fn push_frame(
        &mut self,
        id: &Arc<str>,
        gpu: &Gpu,
        renderer: &Renderer,
        picture: &GpuFrame,
        at: Time,
    ) {
        self.push_frame_inner(id, gpu, renderer, picture, at, false);
    }

    /// Like [`Self::push_frame`], overwriting the latest slot when `at` matches
    /// the last pushed timestamp (e.g. a static source whose filters changed).
    pub(crate) fn push_remade_frame(
        &mut self,
        id: &Arc<str>,
        gpu: &Gpu,
        renderer: &Renderer,
        picture: &GpuFrame,
        at: Time,
    ) {
        self.push_frame_inner(id, gpu, renderer, picture, at, true);
    }

    fn push_frame_inner(
        &mut self,
        id: &Arc<str>,
        gpu: &Gpu,
        renderer: &Renderer,
        picture: &GpuFrame,
        at: Time,
        remade: bool,
    ) {
        let size = (picture.width, picture.height);
        if self
            .rings
            .get(id)
            .is_none_or(|ring| ring.requested_capacity == 0)
        {
            return;
        }

        let Some(slot_bytes) = bytes_per_slot(size.0, size.1) else {
            if let Some(ring) = self.rings.get_mut(id) {
                if ring.byte_clamp_warned != Some(0) {
                    ring.byte_clamp_warned = Some(0);
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "isocastd: temporal ring buffer for source {:?} disabled for invalid/overflowing frame dimensions {}x{}",
                        id,
                        size.0,
                        size.1,
                    );
                }
                ring.frame_size = Some(size);
                ring.byte_budget = 0;
                ring.resize_and_recount(0);
            }
            return;
        };

        let size_changed = {
            let Some(ring) = self.rings.get_mut(id) else {
                return;
            };
            if ring.oom_disabled {
                let smaller = ring
                    .frame_size
                    .and_then(|(w, h)| bytes_per_slot(w, h))
                    .is_some_and(|old| slot_bytes < old);
                if !smaller {
                    return;
                }
                ring.oom_disabled = false;
                ring.byte_clamp_warned = None;
            }
            if let Some(last) = ring.last_at
                && (at < last || (at == last && !remade))
            {
                return;
            }
            if ring.frame_size != Some(size) {
                ring.frame_size = Some(size);
                true
            } else {
                false
            }
        };
        if size_changed {
            self.rebalance_byte_budgets();
        }

        // Check whether this push overwrites a remade latest slot, reuses an
        // existing identical-size oldest slot in place, or allocates a new one.
        let (will_reuse_same_size, mut evicted_bytes, source_budget) = {
            let Some(ring) = self.rings.get_mut(id) else {
                return;
            };
            if ring.oom_disabled || ring.ring.capacity() == 0 {
                return;
            }
            if remade && ring.last_at == Some(at) {
                if let Some((_, latest)) = ring.ring.latest()
                    && (latest.frame.width, latest.frame.height) == size
                {
                    encode_into_slot(gpu, renderer, picture, &latest.texture, size);
                    return;
                }
                ring.pop_latest_slot();
            }
            let full = ring.ring.len() == ring.ring.capacity();
            let oldest = if full {
                ring.ring
                    .oldest()
                    .map(|(_, f)| ((f.frame.width, f.frame.height), f.byte_size))
            } else {
                None
            };
            let same = oldest.is_some_and(|(old_sz, _)| old_sz == size);
            let evict = oldest.map_or(0, |(_, b)| b);
            (same, evict, ring.byte_budget.min(self.max_bytes_per_source))
        };

        let lease = if will_reuse_same_size {
            None
        } else {
            if slot_bytes > source_budget || slot_bytes > self.max_total_bytes {
                return;
            }
            if let Some(ring) = self.rings.get_mut(id) {
                while ring
                    .allocated_bytes()
                    .saturating_sub(evicted_bytes)
                    .saturating_add(slot_bytes)
                    > source_budget
                {
                    if !ring.pop_oldest_slot() {
                        break;
                    }
                    evicted_bytes = 0;
                }
            }
            while self
                .total_allocated_bytes()
                .saturating_sub(evicted_bytes)
                .saturating_add(slot_bytes)
                > self.max_total_bytes
            {
                let Some(victim) = self.evict_victim() else {
                    break;
                };
                if victim == *id {
                    evicted_bytes = 0;
                }
                if let Some(r) = self.rings.get_mut(&victim) {
                    r.pop_oldest_slot();
                }
            }
            let mut reserved = self.budget.try_reserve(slot_bytes);
            if reserved.is_none() && evicted_bytes > 0 {
                if let Some(ring) = self.rings.get_mut(id) {
                    ring.pop_oldest_slot();
                }
                reserved = self.budget.try_reserve(slot_bytes);
            }
            while reserved.is_none() {
                let Some(victim) = self.evict_victim() else {
                    break;
                };
                if let Some(r) = self.rings.get_mut(&victim) {
                    r.pop_oldest_slot();
                }
                reserved = self.budget.try_reserve(slot_bytes);
            }
            let Some(reserved) = reserved else {
                return;
            };
            Some(reserved)
        };

        if let Some(ring) = self.rings.get_mut(id) {
            ring.write_frame(id, gpu, renderer, picture, at, lease);
        }
    }
}

/// Clamp requested per-source temporal ring depths so neither a single source
/// (<= [`MAX_HISTORY_FRAMES`]) nor the combined total across all sources
/// (<= `max_total`, normally [`MAX_TOTAL_HISTORY_FRAMES`]) can allocate
/// unbounded compositor VRAM.
pub(crate) fn clamp_ring_budgets(
    requested: &[(Arc<str>, u32)],
    max_total: usize,
) -> HashMap<Arc<str>, u32> {
    let mut out = HashMap::new();
    let mut remaining = max_total;
    for (id, depth) in requested {
        if *depth == 0 || remaining == 0 {
            continue;
        }
        let capped = (*depth as usize)
            .min(MAX_HISTORY_FRAMES as usize)
            .min(remaining) as u32;
        if capped > 0 {
            out.insert(id.clone(), capped);
            remaining -= capped as usize;
        }
    }
    out
}

/// Default total ring-buffer budget across all sources.
pub(crate) const TOTAL_RING_BUDGET: usize = MAX_TOTAL_HISTORY_FRAMES as usize;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::Picture;

    fn tick_60fps(n: i64) -> Time {
        Time::from_nanos(n * 1_000_000_000 / 60)
    }

    fn tagged_picture(tag: u8) -> Picture {
        Picture {
            width: 2,
            height: 2,
            rgba: vec![tag; 16],
        }
    }

    #[test]
    fn default_history_allocates_zero_ring_slots() {
        let mut ring: TemporalRing<Picture> = TemporalRing::new(0);
        assert_eq!(ring.capacity(), 0);
        assert_eq!(ring.allocated_slots(), 0);
        assert_eq!(ring.len(), 0);
        assert!(ring.push(tick_60fps(0), tagged_picture(1)).is_none());
        let wrote = ring
            .write_slot(tick_60fps(1), |_| Ok::<_, ()>(tagged_picture(2)))
            .unwrap();
        assert!(!wrote);
        assert_eq!(ring.allocated_slots(), 0);
        assert_eq!(ring.len(), 0);
        assert!(ring.sample_closest(tick_60fps(0)).is_none());
    }

    #[test]
    fn ring_recycles_slots_in_place_without_reallocating() {
        let mut ring: TemporalRing<Picture> = TemporalRing::new(4);
        assert_eq!(ring.capacity(), 4);
        assert_eq!(ring.allocated_slots(), 4);

        let mut initial_ptrs = Vec::new();
        for i in 0..4i64 {
            ring.write_slot(tick_60fps(i), |recycled| -> Result<Picture, ()> {
                assert!(recycled.is_none());
                let pic = tagged_picture(i as u8);
                initial_ptrs.push(pic.rgba.as_ptr());
                Ok(pic)
            })
            .unwrap();
        }
        assert_eq!(ring.len(), 4);

        // Once filled, every push recycles the exact existing buffer pointer.
        for i in 4..40i64 {
            ring.write_slot(tick_60fps(i), |recycled| -> Result<Picture, ()> {
                let mut pic = recycled.expect("slot must be recycled once full");
                assert_eq!(pic.rgba.as_ptr(), initial_ptrs[(i as usize) % 4]);
                pic.rgba.fill(i as u8);
                Ok(pic)
            })
            .unwrap();
        }
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.allocated_slots(), 4);
        assert_eq!(ring.oldest().unwrap().1.rgba[0], 36);
        assert_eq!(ring.latest().unwrap().1.rgba[0], 39);
    }

    #[test]
    fn delay_500ms_at_60fps_returns_exact_frame_30_ticks_ago() {
        let mut ring: TemporalRing<u32> = TemporalRing::new(120);
        for tick in 0..90u32 {
            ring.push(tick_60fps(i64::from(tick)), tick);
        }

        let settings = ItemTemporal {
            delay_ms: 500,
            freeze: false,
            speed: 1.0,
        };
        let mut item = TemporalItemState::new(tick_60fps(30), settings);
        for tick in 30..90u32 {
            let (at, &frame_id) = item
                .sample(&ring, settings, tick_60fps(i64::from(tick)), |v| *v)
                .expect("delayed frame present");
            assert_eq!(
                frame_id,
                tick - 30,
                "at tick {tick}, delay_ms=500 at 60fps must return frame {}",
                tick - 30
            );
            assert_eq!(at, tick_60fps(i64::from(tick - 30)));
        }
    }

    #[test]
    fn speed_half_advances_one_frame_every_two_ticks_alongside_live_item() {
        let mut ring: TemporalRing<u32> = TemporalRing::new(120);
        let slomo_cfg = ItemTemporal {
            delay_ms: 0,
            freeze: false,
            speed: 0.5,
        };
        let mut slomo = TemporalItemState::new(tick_60fps(0), slomo_cfg);

        let mut live_seen = Vec::new();
        let mut slomo_seen = Vec::new();

        for tick in 0..12u32 {
            let now = tick_60fps(i64::from(tick));
            ring.push(now, tick);

            // Live item on the exact same source sees 1.0x frames.
            let (_, &live_frame) = ring.latest().unwrap();
            live_seen.push(live_frame);

            // Slow-mo item on the same source advances 1 frame every 2 ticks.
            let (_, &slomo_frame) = slomo.sample(&ring, slomo_cfg, now, |v| *v).unwrap();
            slomo_seen.push(slomo_frame);
        }

        assert_eq!(live_seen, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(slomo_seen, vec![0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
    }

    #[test]
    fn freeze_holds_exact_frame_even_after_ring_wraps() {
        let mut ring: TemporalRing<u32> = TemporalRing::new(16);
        for tick in 0..20u32 {
            ring.push(tick_60fps(i64::from(tick)), tick);
        }

        // Freeze with delay_ms = 100ms (6 frames at 60fps) at tick 19 -> frame 13.
        let freeze_cfg = ItemTemporal {
            delay_ms: 100,
            freeze: true,
            speed: 1.0,
        };
        let mut item = TemporalItemState::new(tick_60fps(19), freeze_cfg);
        let (first_at, &first_id) = item
            .sample(&ring, freeze_cfg, tick_60fps(19), |v| *v)
            .unwrap();
        assert_eq!(first_id, 13);

        // Push 100 more frames, completely wrapping the 16-slot ring multiple times.
        for tick in 20..120u32 {
            let now = tick_60fps(i64::from(tick));
            ring.push(now, tick);
            let (at, &frame_id) = item.sample(&ring, freeze_cfg, now, |v| *v).unwrap();
            assert_eq!(frame_id, 13, "frozen frame must stay locked at tick {tick}");
            assert_eq!(at, first_at);
        }
    }

    #[test]
    fn compiled_scene_separates_live_and_temporal_items_for_same_source() {
        let setup = isocast_protocol::Setup::from_toml(
            r##"
version = 1
name = "t"
canvas = { width = 1280, height = 720, fps = 60 }
sources = [{ id = "cam", kind = "test_pattern", history_frames = 120 }]

[[scenes]]
id = "split"
items = [
  { id = "live", source = "cam", rect = { x = 0, y = 0, width = 640, height = 720 } },
  { id = "slomo", source = "cam", rect = { x = 640, y = 0, width = 640, height = 720 }, temporal = { delay_ms = 500, speed = 0.5 } },
]

[recording]
folder = "."
program = { encoder = { codec = "hevc", quality = 70 } }
"##,
        )
        .unwrap();
        assert!(setup.validate().is_empty(), "{:?}", setup.validate());
        let mut ids = crate::compiled::NodeIds::default();
        let compiled = crate::compiled::compile(
            setup.scenes.clone().into(),
            (1280, 720),
            &mut ids,
            None,
            &setup.keyframes,
            &mut |_| None,
        );
        assert_eq!(compiled.sources.len(), 1);
        assert_eq!(compiled.temporal.len(), 1);
        assert_eq!(compiled.temporal[0].source, 0);
        assert_eq!(compiled.temporal[0].settings.delay_ms, 500);
        assert!((compiled.temporal[0].settings.speed - 0.5).abs() < 1e-6);
        let samples: Vec<_> = compiled.draws.iter().map(|d| d.sample).collect();
        assert_eq!(
            samples,
            vec![
                crate::compiled::Sample::Source(0),
                crate::compiled::Sample::Temporal(0),
            ]
        );
        assert_eq!(compiled.temporal[0].scene, 0);
    }

    #[test]
    fn delay_and_half_speed_stays_behind_live_and_advances_half_rate() {
        let mut ring: TemporalRing<u32> = TemporalRing::new(180);
        // Pre-fill 60 frames (1 second at 60 fps) before activation.
        for tick in 0..60u32 {
            ring.push(tick_60fps(i64::from(tick)), tick);
        }
        let cfg = ItemTemporal {
            delay_ms: 500,
            freeze: false,
            speed: 0.5,
        };
        let mut item = TemporalItemState::new(tick_60fps(60), cfg);
        let mut seen = Vec::new();
        for tick in 60..72u32 {
            let now = tick_60fps(i64::from(tick));
            ring.push(now, tick);
            let (_, &frame_id) = item.sample(&ring, cfg, now, |v| *v).unwrap();
            seen.push(frame_id);
        }
        // Starts 30 frames (500 ms) behind tick 60 -> frame 30, then advances
        // 1 source frame every 2 ticks!
        assert_eq!(seen, vec![30, 30, 31, 31, 32, 32, 33, 33, 34, 34, 35, 35]);
    }

    #[test]
    fn total_ring_budget_is_bounded_and_clear_releases_slots() {
        let requested: Vec<(Arc<str>, u32)> = vec![
            (Arc::from("a"), 600),
            (Arc::from("b"), 600),
            (Arc::from("c"), 600),
        ];
        let budgets = clamp_ring_budgets(&requested, TOTAL_RING_BUDGET);
        let sum: u32 = budgets.values().sum();
        assert_eq!(sum as usize, TOTAL_RING_BUDGET);
        assert_eq!(budgets.get(&Arc::from("a")), Some(&600));
        assert_eq!(budgets.get(&Arc::from("b")), Some(&600));
        assert!(!budgets.contains_key(&Arc::from("c")));

        let mut ring: TemporalRing<Picture> = TemporalRing::new(8);
        for i in 0..8i64 {
            ring.push(tick_60fps(i), tagged_picture(i as u8));
        }
        assert_eq!(ring.len(), 8);
        ring.clear();
        assert_eq!(ring.len(), 0);
        assert!(ring.is_empty());
        assert!(ring.latest().is_none());
    }

    #[test]
    fn byte_budget_clamps_4k_multi_source_and_overflow_dimensions() {
        // Single 4K source requesting 600 frames clamps to 1 GiB / (3840*2160*4) = 32 frames.
        let slot_4k = bytes_per_slot(3840, 2160).expect("4K fits in usize");
        assert_eq!(slot_4k, 3840 * 2160 * 4);
        let cap_4k = clamp_source_byte_capacity(600, (3840, 2160), MAX_RING_BYTES_PER_SOURCE);
        assert_eq!(cap_4k, MAX_RING_BYTES_PER_SOURCE / slot_4k);
        assert_eq!(cap_4k, 32);
        assert!(cap_4k * slot_4k <= MAX_RING_BYTES_PER_SOURCE);

        // 1080p60 with delay_ms = 500 (30 frames ~= 249 MB) fits comfortably without clamping.
        let slot_1080p = bytes_per_slot(1920, 1080).expect("1080p fits in usize");
        assert_eq!(
            clamp_source_byte_capacity(30, (1920, 1080), MAX_RING_BYTES_PER_SOURCE),
            30
        );
        assert_eq!(
            clamp_source_byte_capacity(120, (1920, 1080), MAX_RING_BYTES_PER_SOURCE),
            120
        );

        // Two 4K sources + one 1080p source stay <= 2 GiB total.
        let requested = vec![
            (Arc::from("cam4k_a"), 600, (3840, 2160)),
            (Arc::from("cam4k_b"), 600, (3840, 2160)),
            (Arc::from("cam1080"), 600, (1920, 1080)),
        ];
        let budgets =
            clamp_ring_byte_budgets(&requested, MAX_RING_BYTES_PER_SOURCE, MAX_TOTAL_RING_BYTES);
        let a_frames = budgets[&Arc::from("cam4k_a")];
        let b_frames = budgets[&Arc::from("cam4k_b")];
        let c_frames = budgets[&Arc::from("cam1080")];
        assert!(a_frames > 0 && a_frames <= 32);
        assert!(b_frames > 0 && b_frames <= 32);
        assert!(c_frames > 0 && c_frames <= MAX_RING_BYTES_PER_SOURCE / slot_1080p);
        let total_bytes = a_frames * slot_4k + b_frames * slot_4k + c_frames * slot_1080p;
        assert!(
            total_bytes <= MAX_TOTAL_RING_BYTES,
            "total_bytes {total_bytes} must stay <= {MAX_TOTAL_RING_BYTES}"
        );

        // Overflow and zero dimensions safely yield 0 capacity without panicking.
        assert_eq!(bytes_per_slot(0, 1080), None);
        assert_eq!(bytes_per_slot(1920, 0), None);
        assert_eq!(bytes_per_slot(u32::MAX, u32::MAX), None);
        assert_eq!(
            clamp_source_byte_capacity(600, (u32::MAX, u32::MAX), MAX_RING_BYTES_PER_SOURCE),
            0
        );
        assert_eq!(
            clamp_source_byte_capacity(600, (u32::MAX, 1), MAX_RING_BYTES_PER_SOURCE),
            0
        );
        let overflow_budgets = clamp_ring_byte_budgets(
            &[
                (Arc::from("huge"), 600, (u32::MAX, u32::MAX)),
                (Arc::from("zero"), 600, (0, 0)),
            ],
            MAX_RING_BYTES_PER_SOURCE,
            MAX_TOTAL_RING_BYTES,
        );
        assert_eq!(overflow_budgets[&Arc::from("huge")], 0);
        assert_eq!(overflow_budgets[&Arc::from("zero")], 0);
    }

    #[test]
    fn resolution_resize_upward_shrinks_and_drops_excess_ring_slots() {
        // Fill a 1080p-sized ring (129 slots under 1 GiB) and wrap past capacity,
        // then simulate a resolution jump upward to 4K (32 slots under 1 GiB).
        let cap_1080p = clamp_source_byte_capacity(600, (1920, 1080), MAX_RING_BYTES_PER_SOURCE);
        let cap_4k = clamp_source_byte_capacity(600, (3840, 2160), MAX_RING_BYTES_PER_SOURCE);
        assert_eq!(cap_1080p, 129);
        assert_eq!(cap_4k, 32);

        let mut ring: TemporalRing<u32> = TemporalRing::new(cap_1080p);
        for tick in 0..200u32 {
            ring.push(tick_60fps(i64::from(tick)), tick);
        }
        assert_eq!(ring.len(), cap_1080p);
        assert_eq!(ring.oldest().unwrap().1, &(200 - cap_1080p as u32));
        assert_eq!(ring.latest().unwrap().1, &199);

        // Shrink to 4K capacity: oldest 97 slots dropped, newest 32 preserved in order.
        ring.resize(cap_4k);
        assert_eq!(ring.capacity(), cap_4k);
        assert_eq!(ring.allocated_slots(), cap_4k);
        assert_eq!(ring.len(), cap_4k);
        let remaining: Vec<u32> = ring.iter().copied().collect();
        let expected: Vec<u32> = ((200 - cap_4k as u32)..200).collect();
        assert_eq!(remaining, expected);

        // Subsequent pushes wrap cleanly and `write_slot` failure preserves invariants.
        ring.push(tick_60fps(200), 200);
        assert_eq!(ring.oldest().unwrap().1, &(201 - cap_4k as u32));
        assert_eq!(ring.latest().unwrap().1, &200);

        let err = ring.write_slot(tick_60fps(201), |_| Err::<u32, _>("oom"));
        assert!(err.is_err());
        assert_eq!(ring.len(), cap_4k - 1);
        assert_eq!(ring.oldest().unwrap().1, &(202 - cap_4k as u32));
        assert_eq!(ring.latest().unwrap().1, &200);
        assert!(ring.sample_closest(tick_60fps(200)).is_some());

        // Exercise real GPU `TemporalRings` upward resize and OOM/invalid guard
        // when a GPU adapter is available.
        let Ok(gpu) = Gpu::new() else {
            return;
        };
        let renderer = Renderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm);

        // Guarded allocation rejects invalid / over-limit dimensions cleanly.
        let test_budget = TemporalByteBudget::new(64 * 1024);
        assert!(GpuRingFrame::new(&gpu, &renderer, (u32::MAX, u32::MAX), &test_budget).is_err());
        assert!(GpuRingFrame::new(&gpu, &renderer, (0, 64), &test_budget).is_err());
        assert_eq!(test_budget.used(), 0);

        // Use a small test byte budget (16 KiB/source = 16 slots of 16x16 or
        // 4 slots of 32x32) to verify upward resolution jump shrinks GPU slots
        // without allocating gigabytes.
        let mut rings = TemporalRings::with_byte_limits(16 * 1024, 24 * 1024);
        let src: Arc<str> = Arc::from("cam");
        let unchanged = HashMap::new();
        rings.sync_sources(&[(src.clone(), 60)], &unchanged);

        let small_tex = canvas_texture(&gpu, renderer.format(), (16, 16)).unwrap();
        let small_frame = GpuFrame {
            width: 16,
            height: 16,
            pixels: GpuPixels::Premultiplied(small_tex),
        };
        for tick in 0..20i64 {
            rings.push_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(tick));
        }
        assert_eq!(rings.get(&src).unwrap().ring().capacity(), 16);
        assert_eq!(rings.get(&src).unwrap().ring().len(), 16);
        assert_eq!(rings.total_allocated_bytes(), 16 * 16 * 16 * 4);

        // Jump upward 2x in each dimension (4x bytes/slot -> 4 slots max).
        let big_tex = canvas_texture(&gpu, renderer.format(), (32, 32)).unwrap();
        let big_frame = GpuFrame {
            width: 32,
            height: 32,
            pixels: GpuPixels::Premultiplied(big_tex),
        };
        for tick in 20..26i64 {
            rings.push_frame(&src, &gpu, &renderer, &big_frame, tick_60fps(tick));
            assert!(
                rings.total_allocated_bytes() <= 16 * 1024,
                "allocated bytes {} exceeded per-source budget at tick {tick}",
                rings.total_allocated_bytes()
            );
        }
        assert_eq!(rings.get(&src).unwrap().ring().capacity(), 4);
        assert_eq!(rings.get(&src).unwrap().ring().len(), 4);
        assert_eq!(rings.total_allocated_bytes(), 4 * 32 * 32 * 4);

        // Backward PTS is rejected; depth resize in place keeps newest frames;
        // stepping back down to 16x16 evicts oversized 32x32 slots over byte_budget.
        rings.push_frame(&src, &gpu, &renderer, &big_frame, tick_60fps(10));
        assert_eq!(
            rings.get(&src).unwrap().ring().latest().unwrap().0,
            tick_60fps(25)
        );
        let keep: HashMap<Arc<str>, bool> = [(src.clone(), true)].into();
        rings.sync_sources(&[(src.clone(), 6)], &keep);
        assert_eq!(rings.get(&src).unwrap().ring().len(), 4);
        rings.push_remade_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(25));
        assert!(rings.total_allocated_bytes() <= 6 * 16 * 16 * 4);
        assert_eq!(
            rings
                .get(&src)
                .unwrap()
                .ring()
                .latest()
                .unwrap()
                .1
                .byte_size,
            16 * 16 * 4
        );

        // Shared budget caps two TemporalRings instances plus deep_copy.
        let shared = TemporalByteBudget::new(3 * 1024);
        let mut a = TemporalRings::with_shared_budget(4 * 1024, 4 * 1024, shared.clone());
        let mut b = TemporalRings::with_shared_budget(4 * 1024, 4 * 1024, shared.clone());
        a.sync_sources(&[(src.clone(), 4)], &unchanged);
        b.sync_sources(&[(src.clone(), 4)], &unchanged);
        a.push_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(1));
        a.push_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(2));
        let frozen = a
            .get(&src)
            .unwrap()
            .ring()
            .latest()
            .unwrap()
            .1
            .deep_copy(&gpu, &renderer)
            .expect("fits 3rd KiB");
        assert_eq!(shared.used(), 3 * 1024);
        assert!(frozen.deep_copy(&gpu, &renderer).is_err());
        b.push_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(1));
        assert!(b.get(&src).unwrap().ring().is_empty());
        assert!(!b.get(&src).unwrap().oom_disabled);
        drop(frozen);
        assert_eq!(shared.used(), 2 * 1024);
        b.push_frame(&src, &gpu, &renderer, &small_frame, tick_60fps(1));
        assert_eq!(b.get(&src).unwrap().ring().len(), 1);
    }

    #[test]
    fn speed_zero_holds_past_wrap_and_budget_and_oom_stay_bounded() {
        let mut ring: TemporalRing<u32> = TemporalRing::new(4);
        for i in 0..4u32 {
            ring.push(tick_60fps(i64::from(i)), i);
        }
        assert_eq!(ring.pop_latest(), Some(3));
        assert_eq!(ring.latest().map(|(_, &v)| v), Some(2));
        ring.push(tick_60fps(3), 3);

        let cfg = ItemTemporal {
            delay_ms: 0,
            freeze: false,
            speed: 0.0,
        };
        let mut item = TemporalItemState::new(tick_60fps(3), cfg);
        assert_eq!(
            item.sample(&ring, cfg, tick_60fps(3), |v| *v).unwrap().1,
            &3
        );
        for i in 4..20u32 {
            ring.push(tick_60fps(i64::from(i)), i);
        }
        assert_eq!(
            item.sample(&ring, cfg, tick_60fps(19), |v| *v).unwrap().1,
            &3
        );

        let budget = TemporalByteBudget::new(100);
        let l1 = budget.try_reserve(60).expect("60 fits");
        assert!(budget.try_reserve(50).is_none());
        assert!(budget.try_reserve(usize::MAX).is_none());
        drop(l1);
        assert_eq!(budget.used(), 0);

        // OOM on one ring must not let its sibling expand into its share.
        let mut rings = TemporalRings::with_byte_limits(1024, 1024);
        let a: Arc<str> = Arc::from("a");
        let b: Arc<str> = Arc::from("b");
        rings.sync_sources(&[(a.clone(), 4), (b.clone(), 4)], &HashMap::new());
        rings.rings.get_mut(&a).unwrap().frame_size = Some((8, 8)); // 256 B
        rings.rings.get_mut(&b).unwrap().frame_size = Some((8, 8)); // 256 B
        rings.rebalance_byte_budgets();
        assert_eq!(rings.get(&b).unwrap().ring().capacity(), 2);
        rings.rings.get_mut(&a).unwrap().disable_on_oom("a", "oom");
        rings.rebalance_byte_budgets();
        assert_eq!(rings.get(&b).unwrap().ring().capacity(), 2);
    }
}
