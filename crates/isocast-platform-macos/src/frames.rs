use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use isocast_engine::FrameUse;

use anyhow::{Result, anyhow, bail};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferPoolFlushFlags, CVPixelBufferUnlockBaseAddress, kCVBufferPropagatedAttachmentsKey,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey, kCVPixelBufferHeightKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferPoolAllocationThresholdKey,
    kCVPixelBufferPoolMaximumBufferAgeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVReturnSuccess,
    kCVReturnWouldExceedAllocationThreshold,
};

// Distinct pictures per domain, not delivery counts. An auxiliary consumer
// cannot spend a recording permit, even when both retain the same picture.
// Eight producer slots cover history, the last picture and GPU submissions;
// files keep 32 pictures, auxiliaries share 16, and live stream/replay taps
// keep a separate 16 so disposable monitors cannot starve a live stream and a
// stalled stream cannot starve recording files. Protected compositor inputs
// reserve one cached picture plus their GPU window, for every canvas. Thus a
// stalled passthrough ISO cannot stop the program reading its source.
// The physical bound is the SUM (the distinct union is usually much smaller).
const DOMAINS: usize = 5;
const LIMITS: [usize; DOMAINS] = [
    8,
    32,
    16,
    (isocast_engine::gpu::MAX_FRAMES_IN_FLIGHT + 1) * (isocast_protocol::MAX_EXTRA_CANVASES + 1),
    16,
];
const MAX_FRAMES_IN_FLIGHT: i32 =
    (LIMITS[0] + LIMITS[1] + LIMITS[2] + LIMITS[3] + LIMITS[4]) as i32;
/// `copy_native` pools (legacy AVAssetWriter and the virtual-camera helper)
/// only ever hold transient production frames plus the recording reserve.
const NATIVE_LIMITS: [usize; DOMAINS] = [LIMITS[0], LIMITS[1], 0, 0, 0];
const NATIVE_MAX_FRAMES: i32 = (NATIVE_LIMITS[0] + NATIVE_LIMITS[1]) as i32;
/// How long an unused buffer may sit in a `CVPixelBufferPool` before aging out.
const MAX_BUFFER_AGE_SECS: f64 = 2.0;
/// Minimum interval between opportunistic `CVPixelBufferPool::flush` calls.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Shrink margin below `pool_high_water` that triggers an `ExcessBuffers` flush
/// (avoiding steady-state reallocation of a single recycled buffer).
const FLUSH_SHRINK_MARGIN: usize = 2;

struct SharedPool(CFRetained<CVPixelBufferPool>);

// SAFETY: CVPixelBufferPool is internally synchronized and thread-safe,
// including `CVPixelBufferPoolFlush`.
unsafe impl Send for SharedPool {}
unsafe impl Sync for SharedPool {}

/// Releases a borrowed capture buffer's slot once every domain claim across
/// all `FrameUse` classes has dropped. `PixelBuffer.0` drops before its
/// `Lease`, so the `CVPixelBuffer` is released before `fetch_sub` runs.
struct Borrow(Arc<AtomicUsize>);

impl Drop for Borrow {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

static POOLS: Mutex<Vec<Weak<Budget>>> = Mutex::new(Vec::new());
static NEXT_POOL: AtomicU64 = AtomicU64::new(1);

/// Isolated developer exercise: ISOCAST_FRAME_STALL=iso|live holds one
/// native-consumer worker for 600 ms, two seconds after it starts accepting
/// real pictures. It does not stop the GPU, the daemon, or VT callbacks.
pub(crate) fn stall_consumer(target: &str) {
    static BEGAN: OnceLock<Instant> = OnceLock::new();
    static FIRED: AtomicBool = AtomicBool::new(false);
    if !isocast_diagnostics::developer()
        || isocast_protocol::api::path_env("ISOCAST_SOCKET").is_none()
        || std::env::var("ISOCAST_FRAME_STALL").ok().as_deref() != Some(target)
        || BEGAN.get_or_init(Instant::now).elapsed() < Duration::from_secs(2)
        || FIRED.swap(true, Ordering::AcqRel)
    {
        return;
    }
    isocast_diagnostics::diagnostic!("warn"; "injected {target} consumer stall for 600 ms (not a VT reset)");
    std::thread::sleep(Duration::from_millis(600));
    isocast_diagnostics::diagnostic!("info"; "injected {target} consumer stall ended");
}

#[derive(Default)]
struct Usage {
    next: u64,
    frames: HashMap<u64, [usize; DOMAINS]>,
    used: [usize; DOMAINS],
    peak: usize,
    /// Distinct live buffers allocated from the owned `CVPixelBufferPool`
    /// (excludes zero-copy borrowed capture buffers).
    pool_live: usize,
    /// Highest `pool_live` seen since the last flush.
    pool_high_water: usize,
    last_flush: Option<Instant>,
    /// Threads blocked in `Budget::wrap` waiting for a production slot.
    waiters: usize,
    refused: [u64; DOMAINS],
    allocation_refused: u64,
    notices: [Option<Instant>; DOMAINS + 1],
}

impl Usage {
    fn notice(&mut self, domain: usize) -> bool {
        let now = Instant::now();
        if self.notices[domain]
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return false;
        }
        self.notices[domain] = Some(now);
        true
    }
}

struct Refusal {
    domain: usize,
    count: u64,
    distinct: usize,
    notice: bool,
}

pub(crate) struct Budget {
    id: u64,
    purpose: &'static str,
    size: (u32, u32),
    format: u32,
    owner: String,
    limits: [usize; DOMAINS],
    /// Application-owned reorder pictures held inside a decoder, in the
    /// same ledger as its returned pictures (not an unaccounted second pool).
    decoder_reorder: usize,
    opaque_native: AtomicBool,
    pool: Option<SharedPool>,
    usage: Mutex<Usage>,
    available: Condvar,
}

impl Budget {
    pub(crate) fn new(purpose: &'static str, size: (u32, u32), format: u32) -> Arc<Self> {
        Self::with_decoder_reorder(purpose, size, format, 0)
    }

    pub(crate) fn with_decoder_reorder(
        purpose: &'static str,
        size: (u32, u32),
        format: u32,
        decoder_reorder: usize,
    ) -> Arc<Self> {
        Self::create(purpose, size, format, LIMITS, decoder_reorder, None)
    }

    fn create(
        purpose: &'static str,
        size: (u32, u32),
        format: u32,
        limits: [usize; DOMAINS],
        decoder_reorder: usize,
        pool: Option<CFRetained<CVPixelBufferPool>>,
    ) -> Arc<Self> {
        let initial = Usage {
            last_flush: pool.as_ref().map(|_| Instant::now()),
            ..Usage::default()
        };
        let budget = Arc::new(Self {
            id: NEXT_POOL.fetch_add(1, Ordering::Relaxed),
            purpose,
            size,
            format,
            owner: std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned(),
            limits,
            decoder_reorder,
            opaque_native: AtomicBool::new(false),
            pool: pool.map(SharedPool),
            usage: Mutex::new(initial),
            available: Condvar::new(),
        });
        let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
        pools.retain(|pool| pool.strong_count() != 0);
        pools.push(Arc::downgrade(&budget));
        budget
    }

    fn limit(&self, domain: usize) -> usize {
        self.limits[domain] + if domain == 0 { self.decoder_reorder } else { 0 }
    }

    fn physical_limit(&self) -> usize {
        self.limits.iter().sum::<usize>() + self.decoder_reorder
    }

    fn acquire(
        self: &Arc<Self>,
        native_id: Option<u64>,
        from_pool: bool,
        borrow: Option<Arc<Borrow>>,
    ) -> Option<Lease> {
        let mut state = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let first = native_id
            .and_then(|id| state.frames.get(&id))
            .is_none_or(|refs| refs[0] == 0);
        if first && state.used[0] >= self.limit(0) {
            let refused = Self::refuse(&mut state, 0);
            drop(state);
            self.report(refused);
            return None;
        }
        let id = native_id.unwrap_or_else(|| {
            state.next += 1;
            state.next
        });
        let is_new = !state.frames.contains_key(&id);
        state.frames.entry(id).or_default()[0] += 1;
        state.used[0] += usize::from(first);
        if from_pool && is_new {
            state.pool_live += 1;
            state.pool_high_water = state.pool_high_water.max(state.pool_live);
        }
        state.peak = state.peak.max(state.frames.len());
        drop(state);
        Some(Lease(Arc::new(Claim {
            budget: self.clone(),
            id,
            usage: FrameUse::Production,
            from_pool,
            borrow,
        })))
    }

    /// Rate-limited pool flush: frees all unused buffers after a burst shrinks
    /// (or when idle), and otherwise reclaims buffers past `MAX_BUFFER_AGE_SECS`.
    fn maybe_flush(&self, now: Instant) {
        let Some(pool) = &self.pool else {
            return;
        };
        let flags = {
            let mut state = self.usage.lock().unwrap_or_else(|e| e.into_inner());
            if state.pool_high_water == 0
                || state
                    .last_flush
                    .is_some_and(|last| now.saturating_duration_since(last) < FLUSH_INTERVAL)
            {
                return;
            }
            let shrank = state.pool_live == 0
                || state.pool_live + FLUSH_SHRINK_MARGIN < state.pool_high_water;
            state.last_flush = Some(now);
            state.pool_high_water = state.pool_live;
            if shrank {
                CVPixelBufferPoolFlushFlags::ExcessBuffers
            } else {
                CVPixelBufferPoolFlushFlags(0)
            }
        };
        pool.0.flush(flags);
    }

    /// Only counters and a primitive notice under the hot ownership lock.
    fn refuse(state: &mut Usage, class: usize) -> Refusal {
        state.refused[class] += 1;
        REFUSED[class].fetch_add(1, Ordering::Relaxed);
        Refusal {
            domain: class,
            count: state.refused[class],
            distinct: state.frames.len(),
            notice: state.notice(class),
        }
    }

    fn report(&self, refused: Refusal) {
        if refused.domain == FrameUse::Auxiliary as usize {
            isocast_engine::governor::frame_pressure();
        }
        if refused.notice {
            isocast_diagnostics::output::deferred(
                "warn",
                module_path!(),
                format!(
                    "frame budget {} ({}): domain {} refused {} picture(s), distinct {} / {}",
                    self.id,
                    self.purpose,
                    refused.domain,
                    refused.count,
                    refused.distinct,
                    self.physical_limit()
                ),
            );
        }
    }

    /// Decoder output has no owned CV pool. Bound its application-visible
    /// frames with the same ledger, without copying or changing its format.
    pub(crate) fn wrap(self: &Arc<Self>, buffer: CFRetained<CVPixelBuffer>) -> Result<PixelBuffer> {
        self.wrap_timeout(buffer, Duration::from_secs(1))
    }

    fn wrap_timeout(
        self: &Arc<Self>,
        buffer: CFRetained<CVPixelBuffer>,
        timeout: Duration,
    ) -> Result<PixelBuffer> {
        // Two decoder samples may reference the same native buffer. Its CF
        // identity stays unique while any lease retains it; count it once.
        let id = (&*buffer as *const CVPixelBuffer) as usize as u64;
        let deadline = Instant::now() + timeout;
        let mut state = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let first = state.frames.get(&id).is_none_or(|refs| refs[0] == 0);
            if !first || state.used[0] < self.limit(0) {
                state.frames.entry(id).or_default()[0] += 1;
                state.used[0] += usize::from(first);
                state.peak = state.peak.max(state.frames.len());
                drop(state);
                return Ok(PixelBuffer(
                    buffer,
                    Lease(Arc::new(Claim {
                        budget: self.clone(),
                        id,
                        usage: FrameUse::Production,
                        from_pool: false,
                        borrow: None,
                    })),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let refused = Self::refuse(&mut state, 0);
                drop(state);
                self.report(refused);
                bail!(
                    "frame budget {}: decoder production reserve did not recover in one second",
                    self.id
                );
            }
            state.waiters += 1;
            let (guard, _) = self
                .available
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            state.waiters -= 1;
        }
    }
}

static REFUSED: [AtomicU64; DOMAINS] = [const { AtomicU64::new(0) }; DOMAINS];
static ALLOCATION_REFUSED: AtomicU64 = AtomicU64::new(0);

// Every reference has a domain. A pool counts a distinct buffer once per
// domain, not once per delivery. The native buffer field drops BEFORE this
// lease, so an available permit never precedes the actual CV release.
#[derive(Clone)]
struct Lease(Arc<Claim>);

// Ordinary clones share a domain claim. Only its first/last ownership touches
// the ledger; independently acquired claims still deduplicate by buffer/domain.
struct Claim {
    budget: Arc<Budget>,
    id: u64,
    usage: FrameUse,
    from_pool: bool,
    borrow: Option<Arc<Borrow>>,
}

impl Lease {
    fn retain(&self, usage: FrameUse) -> Option<Self> {
        if self.0.usage == usage {
            return Some(self.clone());
        }
        let claim = &self.0;
        let mut state = claim.budget.usage.lock().unwrap_or_else(|e| e.into_inner());
        let class = usage as usize;
        let limit = claim.budget.limit(class);
        let first = state.frames[&claim.id][class] == 0;
        if first && state.used[class] >= limit {
            let refused = Budget::refuse(&mut state, class);
            drop(state);
            claim.budget.report(refused);
            return None;
        }
        state.frames.get_mut(&claim.id).expect("live frame")[class] += 1;
        state.used[class] += usize::from(first);
        if first && usage == FrameUse::Auxiliary && limit > 0 && state.used[class] == limit {
            isocast_engine::governor::frame_budget_full(true);
        }
        drop(state);
        Some(Self(Arc::new(Claim {
            budget: claim.budget.clone(),
            id: claim.id,
            usage,
            from_pool: claim.from_pool,
            borrow: claim.borrow.clone(),
        })))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let (wake, flush) = {
            let mut state = self.budget.usage.lock().unwrap_or_else(|e| e.into_inner());
            let refs = state.frames.get_mut(&self.id).expect("live frame");
            let class = self.usage as usize;
            let limit = self.budget.limit(class);
            refs[class] -= 1;
            let last_class = refs[class] == 0;
            let last = refs.iter().all(|refs| *refs == 0);
            if last_class
                && self.usage == FrameUse::Auxiliary
                && limit > 0
                && state.used[class] == limit
            {
                isocast_engine::governor::frame_budget_full(false);
            }
            state.used[class] -= usize::from(last_class);
            let mut flush = false;
            if last {
                state.frames.remove(&self.id);
                if self.from_pool {
                    state.pool_live -= 1;
                    let shrank = (state.pool_live == 0 && state.pool_high_water > 0)
                        || state.pool_live + FLUSH_SHRINK_MARGIN < state.pool_high_water;
                    if shrank && self.budget.pool.is_some() {
                        let now = Instant::now();
                        if state
                            .last_flush
                            .is_none_or(|t| now.saturating_duration_since(t) >= FLUSH_INTERVAL)
                        {
                            state.last_flush = Some(now);
                            state.pool_high_water = state.pool_live;
                            flush = true;
                        }
                    }
                }
            }
            let wake = last_class && class == 0 && state.waiters > 0 && state.used[0] < limit;
            (wake, flush)
        };
        if wake {
            self.budget.available.notify_one();
        }
        if flush && let Some(pool) = &self.budget.pool {
            pool.0.flush(CVPixelBufferPoolFlushFlags::ExcessBuffers);
        }
    }
}

pub(crate) fn diagnostics() -> serde_json::Value {
    let shared = isocast_surfaces::retained_surfaces();
    let pools: Vec<_> = {
        let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
        pools.retain(|pool| pool.strong_count() != 0);
        pools.iter().filter_map(Weak::upgrade).collect()
    };
    let pools: Vec<_> = pools.into_iter().map(|pool| {
        let (distinct, peak, used, refused, allocation_refused) = {
            let state = pool.usage.lock().unwrap_or_else(|e| e.into_inner());
            (state.frames.len(), state.peak, state.used, state.refused, state.allocation_refused)
        };
        let opaque = pool.opaque_native.load(Ordering::Relaxed);
        serde_json::json!({
            "id": pool.id, "purpose": pool.purpose, "owner": pool.owner, "size": pool.size, "pixel_format": pool.format,
            "distinct": if opaque { None } else { Some(distinct) }, "peak": peak,
            "application_distinct": distinct,
            "opaque_native_reservation": if opaque { pool.physical_limit() } else { 0 },
            "decoder_reorder": pool.decoder_reorder,
            "production_reserve": pool.limit(0), "physical_limit": pool.physical_limit(),
            "production": used[0], "recording": used[1], "auxiliary": used[2],
            "composition": used[3], "streaming": used[4],
            "refused": refused, "allocation_refused": allocation_refused,
            "invariant": used.iter().enumerate().all(|(domain, used)| *used <= pool.limit(domain))
                && distinct <= pool.physical_limit(),
        })
    }).collect();
    serde_json::json!({
        "physical_limit": MAX_FRAMES_IN_FLIGHT, "production_reserve": LIMITS[0],
        "recording_reserve": LIMITS[1], "auxiliary_limit": LIMITS[2],
        "composition_reserve": LIMITS[3], "streaming_limit": LIMITS[4],
        "limits": "top-level reserves are defaults; each pool includes its decoder_reorder in production_reserve and physical_limit",
        "refusal_domains": ["production", "recording", "auxiliary", "composition", "streaming"],
        "counts": "distinct buffers; a shared picture counts once in each domain, once in the physical union",
        "refused": REFUSED.each_ref().map(|n| n.load(Ordering::Relaxed)),
        "allocation_refused": ALLOCATION_REFUSED.load(Ordering::Relaxed),
        "opaque_native": "AVAssetWriter uses an independent threshold-limited pool; charge its entire physical reserve, not an invented native in-use count",
        "shared_surfaces": {"distinct": shared.0, "bytes": shared.1, "max_ring_slots": isocast_surfaces::MAX_SLOTS,
            "ownership": "independent viewer rings and Mach handoffs; source reads hold auxiliary permits through GPU completion"},
        "virtual_camera_native_reservation": NATIVE_MAX_FRAMES,
        "virtual_camera_native": "when enabled, the helper has its own threshold-limited copy pool; CMIO cannot retain a parent pool buffer",
        "invariant": pools.iter().all(|pool| pool["invariant"] == true) && ALLOCATION_REFUSED.load(Ordering::Relaxed) == 0, "pools": pools,
    })
}

/// A retained `CVPixelBuffer`. Cloning shares the same pixels.
#[derive(Clone)]
pub struct PixelBuffer(pub CFRetained<CVPixelBuffer>, Lease);

impl PixelBuffer {
    #[cfg(test)]
    pub(crate) fn from_raw_for_test(buffer: CFRetained<CVPixelBuffer>) -> Self {
        let size = (
            CVPixelBufferGetWidth(&buffer) as u32,
            CVPixelBufferGetHeight(&buffer) as u32,
        );
        let budget = Budget::new("test", size, CVPixelBufferGetPixelFormatType(&buffer));
        let lease = budget
            .acquire(None, false, None)
            .expect("fresh test budget");
        Self(buffer, lease)
    }
    pub(crate) fn retain(&self, usage: FrameUse) -> Option<Self> {
        self.1
            .retain(usage)
            .map(|lease| Self(self.0.clone(), lease))
    }
}

/// A source frame/permit lives through native completion, including synchronous
/// callbacks, submission errors and invalidation without a callback. Cookies
/// are removed exactly once; neither native call site owns a raw Box.
#[derive(Default)]
pub(crate) struct NativeFrames {
    next: AtomicUsize,
    pending: Mutex<HashMap<usize, NativeFrame>>,
}

pub(crate) struct NativeFrame {
    pub submitted: u64,
    _frame: PixelBuffer,
}

impl NativeFrames {
    pub(crate) fn insert(&self, frame: PixelBuffer, submitted: u64) -> *mut c_void {
        let cookie = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                cookie,
                NativeFrame {
                    submitted,
                    _frame: frame,
                },
            );
        cookie as *mut c_void
    }

    pub(crate) fn take(&self, cookie: *mut c_void) -> Option<NativeFrame> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(cookie as usize))
    }

    pub(crate) fn drain(&self) -> Vec<NativeFrame> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, frame)| frame)
            .collect()
    }
}

// SAFETY: CoreVideo buffers are reference counted atomically and may be used
// from any thread. Pixels are only written before a frame is shared.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

/// An ingress frame prepared by [`FramePool::adopt_or_copy`]. Calling
/// [`PreparedFrame::finish`] performs any spill copy outside the caller's pool
/// mutex.
pub(crate) enum PreparedFrame {
    /// Zero-copy borrow of the capture buffer (must not have its pixels or
    /// `ShouldPropagate` attachments mutated).
    Borrowed(PixelBuffer),
    /// Newly reserved pool buffer awaiting [`PreparedFrame::finish`].
    Copy(PixelBuffer),
}

impl PreparedFrame {
    pub(crate) fn finish(self, source: &CVPixelBuffer) -> Result<PixelBuffer> {
        match self {
            Self::Borrowed(frame) => Ok(frame),
            Self::Copy(target) => {
                copy_into(source, &target)?;
                Ok(target)
            }
        }
    }
}

fn try_reserve_borrow(borrowed: &AtomicUsize, max_borrowed: usize) -> bool {
    let mut live = borrowed.load(Ordering::Acquire);
    loop {
        if live >= max_borrowed {
            return false;
        }
        match borrowed.compare_exchange_weak(live, live + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(current) => live = current,
        }
    }
}

fn bytes_per_sample(format: u32) -> Result<usize> {
    match format {
        f if f == kCVPixelFormatType_32BGRA => Ok(4),
        f if f == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || f == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange =>
        {
            Ok(1)
        }
        f if f == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            || f == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange =>
        {
            Ok(2)
        }
        _ => bail!("cannot isolate pixel format {format:#x} without changing its format"),
    }
}

fn copy_into(source: &CVPixelBuffer, target: &PixelBuffer) -> Result<()> {
    let format = CVPixelBufferGetPixelFormatType(source);
    let bytes = bytes_per_sample(format)?;
    let _source_lock = Locked::new(source, CVPixelBufferLockFlags::ReadOnly)?;
    let target_lock = Locked::new(&target.0, CVPixelBufferLockFlags(0))?;
    let planes = CVPixelBufferGetPlaneCount(source);
    if planes != CVPixelBufferGetPlaneCount(&target.0)
        || (format != kCVPixelFormatType_32BGRA && planes != 2)
    {
        bail!("cannot isolate a frame with unexpected planes");
    }
    for plane in 0..planes.max(1) {
        let layout = |buffer: &CVPixelBuffer| {
            if planes == 0 {
                (
                    CVPixelBufferGetBaseAddress(buffer),
                    CVPixelBufferGetBytesPerRow(buffer),
                    CVPixelBufferGetWidth(buffer),
                    CVPixelBufferGetHeight(buffer),
                )
            } else {
                (
                    CVPixelBufferGetBaseAddressOfPlane(buffer, plane),
                    CVPixelBufferGetBytesPerRowOfPlane(buffer, plane),
                    CVPixelBufferGetWidthOfPlane(buffer, plane),
                    CVPixelBufferGetHeightOfPlane(buffer, plane),
                )
            }
        };
        let (from, from_stride, width, height) = layout(source);
        let (to, to_stride, to_width, to_height) = layout(&target.0);
        let row = width * bytes * if planes > 0 && plane == 1 { 2 } else { 1 };
        if from.is_null()
            || to.is_null()
            || from_stride < row
            || to_stride < row
            || (width, height) != (to_width, to_height)
        {
            bail!("cannot isolate a frame with unexpected plane dimensions");
        }
        if from_stride == row && to_stride == row {
            // SAFETY: locked, independent, tightly packed planes of `row * height` bytes.
            unsafe {
                ptr::copy_nonoverlapping(from.cast::<u8>(), to.cast::<u8>(), row * height);
            }
        } else {
            for y in 0..height {
                // SAFETY: locked, independent buffers; both rows have `row` bytes.
                unsafe {
                    ptr::copy_nonoverlapping(
                        from.cast::<u8>().add(y * from_stride),
                        to.cast::<u8>().add(y * to_stride),
                        row,
                    )
                };
            }
        }
    }
    target.0.remove_all_attachments();
    source.propagate_attachments(&target.0);
    drop(target_lock);
    Ok(())
}

/// IOSurface-backed pixel buffers of one size and format: BGRA, or 8-/10-bit
/// 4:2:0 Y'CbCr (video range, tagged Rec. 709) for the GPU to convert into.
pub struct FramePool {
    pool: CFRetained<CVPixelBufferPool>,
    aux_attributes: CFRetained<CFDictionary<CFString, CFNumber>>,
    budget: Arc<Budget>,
    last_flush_check: Instant,
}

// SAFETY: CVPixelBufferPool is thread-safe; the pool is used by one thread
// at a time anyway.
unsafe impl Send for FramePool {}

impl Drop for FramePool {
    fn drop(&mut self) {
        // Live CVPixelBuffers retain their pool; drop unused buffers now so
        // one lingering frame cannot keep an entire burst alive.
        self.pool.flush(CVPixelBufferPoolFlushFlags::ExcessBuffers);
    }
}

impl FramePool {
    pub(crate) fn reserve_native(&self) {
        self.budget.opaque_native.store(true, Ordering::Relaxed);
    }

    /// Free all currently unused buffers in this pool immediately.
    pub(crate) fn flush_excess(&self) {
        self.pool.flush(CVPixelBufferPoolFlushFlags::ExcessBuffers);
    }

    fn check_flush(&mut self) {
        let now = Instant::now();
        if now.saturating_duration_since(self.last_flush_check) >= FLUSH_INTERVAL {
            self.last_flush_check = now;
            self.budget.maybe_flush(now);
        }
    }

    fn ensure<'a>(
        pool: &'a mut Option<Self>,
        source: &CVPixelBuffer,
        limits: [usize; DOMAINS],
        purpose: &'static str,
    ) -> Result<&'a mut Self> {
        let size = (
            CVPixelBufferGetWidth(source) as u32,
            CVPixelBufferGetHeight(source) as u32,
        );
        let format = CVPixelBufferGetPixelFormatType(source);
        let _ = bytes_per_sample(format)?;
        if pool.as_ref().is_none_or(|p| {
            p.budget.size != size || p.budget.format != format || p.budget.limits != limits
        }) {
            *pool = Some(Self::with_options(
                size.0, size.1, format, limits, true, purpose,
            )?);
        }
        Ok(pool.as_mut().expect("made above"))
    }

    /// AVAssetWriter has no source-release callback. Give it an independent
    /// bounded pool and account for its entire reservation conservatively.
    pub(crate) fn copy_native(
        pool: &mut Option<Self>,
        source: &CVPixelBuffer,
    ) -> Result<Option<PixelBuffer>> {
        use isocast_engine::FramePool as _;
        let owned = Self::ensure(pool, source, NATIVE_LIMITS, "native")?;
        owned.reserve_native();
        let Some(target) = owned.take()? else {
            return Ok(None);
        };
        copy_into(source, &target)?;
        Ok(target.retain(FrameUse::Recording))
    }

    /// Non-blocking, watermark-gated zero-copy ingress for capture buffers.
    ///
    /// Borrows `source` directly (charging the same [`Budget`] and counting
    /// `borrowed` across all five [`FrameUse`] domains until the final clone
    /// drops) while fewer than `max_borrowed` buffers are live and `source` is
    /// backed by a matching `IOSurface`. Otherwise reserves a pool buffer so
    /// the caller can copy outside its lock.
    ///
    /// Callers that need to set `ShouldPropagate` attachments must pass
    /// `max_borrowed = 0`: CoreVideo shares `ShouldPropagate` attachments
    /// across `CVPixelBuffer`s wrapping the same `IOSurface`, so even a fresh
    /// `CVPixelBufferCreateWithIOSurface` header would mutate `source`.
    pub(crate) fn adopt_or_copy(
        pool: &mut Option<Self>,
        source: &CVPixelBuffer,
        borrowed: &Arc<AtomicUsize>,
        max_borrowed: usize,
    ) -> Result<Option<PreparedFrame>> {
        use isocast_engine::FramePool as _;
        let owned = Self::ensure(pool, source, LIMITS, "pool")?;
        let (width, height) = owned.budget.size;
        let format = owned.budget.format;
        let planes = CVPixelBufferGetPlaneCount(source);
        let planes_ok = if format == kCVPixelFormatType_32BGRA {
            planes == 0
        } else {
            planes == 2
        };
        if planes_ok
            && max_borrowed > 0
            && let Some(surface) = CVPixelBufferGetIOSurface(Some(source))
            && surface.width() == width as usize
            && surface.height() == height as usize
            && surface.pixel_format() == format
            && try_reserve_borrow(borrowed, max_borrowed)
        {
            let guard = Arc::new(Borrow(borrowed.clone()));
            let Some(lease) = owned.budget.acquire(None, false, Some(guard)) else {
                return Ok(None);
            };
            // SAFETY: `source` is a valid live `CVPixelBuffer` reference.
            let retained = unsafe { CFRetained::retain(NonNull::from(source)) };
            owned.check_flush();
            return Ok(Some(PreparedFrame::Borrowed(PixelBuffer(retained, lease))));
        }
        Ok(owned.take()?.map(PreparedFrame::Copy))
    }

    /// Copy scarce capture buffers at ingress, before any downstream owner
    /// can pin ScreenCaptureKit/AVCapture's much smaller private pools. Preserve
    /// all 8/10-bit planes and colour attachments; do not pass through BGRA.
    pub(crate) fn copy(
        pool: &mut Option<Self>,
        source: &CVPixelBuffer,
    ) -> Result<Option<PixelBuffer>> {
        use isocast_engine::FramePool as _;
        let owned = Self::ensure(pool, source, LIMITS, "pool")?;
        let Some(target) = owned.take()? else {
            return Ok(None);
        };
        copy_into(source, &target)?;
        Ok(Some(target))
    }

    /// A black frame, like those copied into this pool. `None` if every frame
    /// is in use.
    pub(crate) fn black(&mut self) -> Result<Option<PixelBuffer>> {
        use isocast_engine::FramePool as _;
        // Video-range luma and neutral chroma. 10-bit samples are the high
        // bits of 16.
        let planes: [[u8; 2]; 2] = match self.budget.format {
            f if f == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => [[16; 2], [128; 2]],
            f if f == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange => {
                [64u16 << 6, 512 << 6].map(u16::to_ne_bytes)
            }
            format => bail!("no black for pixel format {format:#x}"),
        };
        let Some(frame) = self.take()? else {
            return Ok(None);
        };
        let lock = Locked::new(&frame.0, CVPixelBufferLockFlags(0))?;
        for (plane, value) in planes.into_iter().enumerate() {
            let base = CVPixelBufferGetBaseAddressOfPlane(&frame.0, plane).cast::<u8>();
            let len = CVPixelBufferGetBytesPerRowOfPlane(&frame.0, plane)
                * CVPixelBufferGetHeightOfPlane(&frame.0, plane);
            if base.is_null() {
                bail!("a frame has no plane {plane}");
            }
            // SAFETY: the locked plane holds `bytes per row × height` bytes.
            let bytes = unsafe { slice::from_raw_parts_mut(base, len) };
            bytes.as_chunks_mut::<2>().0.fill(value);
        }
        drop(lock);
        frame.0.remove_all_attachments();
        Ok(Some(frame))
    }

    /// BGRA frames.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Self::with_format(width, height, kCVPixelFormatType_32BGRA)
    }

    /// Small, non-Metal BGRA pool for transient CPU/VideoToolbox scratch work
    /// (such as JPEG monitor snapshots) that never enters recording or render
    /// domains.
    pub(crate) fn scratch_bgra(width: u32, height: u32, capacity: usize) -> Result<Self> {
        Self::with_options(
            width,
            height,
            kCVPixelFormatType_32BGRA,
            [capacity.max(1), 0, 0, 0, 0],
            false,
            "scratch",
        )
    }

    /// 8-bit 4:2:0 Y'CbCr frames in video range, tagged Rec. 709: what the
    /// encoders take without converting, at under half BGRA's size.
    pub fn ycbcr(width: u32, height: u32) -> Result<Self> {
        Self::with_format(
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        )
    }

    /// 10-bit 4:2:0 Y'CbCr frames (`x420`, MSB-aligned in 16-bit planes) in
    /// video range, tagged Rec. 709 (`ShouldPropagate`) on creation so 10-bit
    /// HEVC Main 10 and ProRes encoders avoid an 8-to-10-bit widening pass.
    pub fn ycbcr_10bit(width: u32, height: u32) -> Result<Self> {
        Self::with_format(
            width,
            height,
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        )
    }

    fn with_format(width: u32, height: u32, pixel_format: u32) -> Result<Self> {
        Self::with_options(width, height, pixel_format, LIMITS, true, "pool")
    }

    fn with_options(
        width: u32,
        height: u32,
        pixel_format: u32,
        limits: [usize; DOMAINS],
        metal_compatible: bool,
        purpose: &'static str,
    ) -> Result<Self> {
        let max = isocast_protocol::MAX_PICTURE_DIMENSION;
        if width == 0 || height == 0 || width > max || height > max {
            bail!("frame pool size {width}×{height} is outside the 1..={max} px limit");
        }
        let size = (width, height);
        let format = CFNumber::new_i32(pixel_format as i32);
        let width = CFNumber::new_i32(width as i32);
        let height = CFNumber::new_i32(height as i32);
        let io_surface = CFDictionary::<CFString, CFType>::empty();
        // The GPU can draw into them (the compositor) or read them.
        let metal = CFBoolean::new(true);
        // Every frame says how its Y'CbCr encodes colour, so encoders and
        // readers don't guess.
        let colour = unsafe {
            CFDictionary::<CFString, CFString>::from_slices(
                &[
                    kCVImageBufferYCbCrMatrixKey,
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferTransferFunctionKey,
                ],
                &[
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ],
            )
        };
        let mut keys = unsafe {
            vec![
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferWidthKey,
                kCVPixelBufferHeightKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ]
        };
        let mut values: Vec<&CFType> = vec![&format, &width, &height, &io_surface];
        if metal_compatible {
            keys.push(unsafe { kCVPixelBufferMetalCompatibilityKey });
            values.push(metal);
        }
        if pixel_format != kCVPixelFormatType_32BGRA {
            keys.push(unsafe { kCVBufferPropagatedAttachmentsKey });
            values.push(&colour);
        }
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        let max_age = CFNumber::new_f64(MAX_BUFFER_AGE_SECS);
        let pool_attributes = unsafe {
            CFDictionary::<CFString, CFNumber>::from_slices(
                &[kCVPixelBufferPoolMaximumBufferAgeKey],
                &[&*max_age],
            )
        };
        let mut pool = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create(
                None,
                Some(pool_attributes.as_opaque()),
                Some(attributes.as_opaque()),
                NonNull::from(&mut pool),
            )
        };
        let Some(pool) = NonNull::new(pool).filter(|_| status == kCVReturnSuccess) else {
            bail!("could not create a pixel buffer pool (CoreVideo error {status})");
        };
        let pool = unsafe { CFRetained::from_raw(pool) };
        let cap = i32::try_from(limits.iter().sum::<usize>()).unwrap_or(i32::MAX);
        let threshold = CFNumber::new_i32(cap);
        let aux_attributes = unsafe {
            CFDictionary::from_slices(&[kCVPixelBufferPoolAllocationThresholdKey], &[&*threshold])
        };
        let budget = Budget::create(purpose, size, pixel_format, limits, 0, Some(pool.clone()));
        Ok(Self {
            pool,
            aux_attributes,
            budget,
            last_flush_check: Instant::now(),
        })
    }
}

struct Locked<'a>(&'a CVPixelBuffer, CVPixelBufferLockFlags);

impl<'a> Locked<'a> {
    fn new(buffer: &'a CVPixelBuffer, flags: CVPixelBufferLockFlags) -> Result<Self> {
        let status = unsafe { CVPixelBufferLockBaseAddress(buffer, flags) };
        if status != kCVReturnSuccess {
            bail!("could not lock a frame (CoreVideo error {status})")
        }
        Ok(Self(buffer, flags))
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, self.1) };
    }
}

impl isocast_engine::FramePool for FramePool {
    type Frame = PixelBuffer;

    fn draw(&mut self, draw: &mut dyn FnMut(&mut [u8], usize)) -> Result<Option<PixelBuffer>> {
        let Some(frame) = self.take()? else {
            return Ok(None);
        };
        let buffer = &frame.0;
        if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
            bail!("only BGRA frames are drawn on the CPU");
        }
        let lock = Locked::new(buffer, CVPixelBufferLockFlags(0))?;
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let len = stride
            .checked_mul(CVPixelBufferGetHeight(buffer))
            .ok_or_else(|| anyhow!("frame byte length overflow"))?;
        let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
        if base.is_null() {
            bail!("locked BGRA frame has no base address");
        }
        // SAFETY: the buffer is locked, `base` is non-null, and a locked BGRA
        // buffer holds `bytes per row × height` bytes at its base address.
        draw(unsafe { slice::from_raw_parts_mut(base, len) }, stride);
        drop(lock);
        Ok(Some(frame))
    }

    fn take(&mut self) -> Result<Option<PixelBuffer>> {
        let Some(lease) = self.budget.acquire(None, true, None) else {
            return Ok(None);
        };
        let mut buffer = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create_pixel_buffer_with_aux_attributes(
                None,
                &self.pool,
                Some(self.aux_attributes.as_opaque()),
                NonNull::from(&mut buffer),
            )
        };
        if status == kCVReturnWouldExceedAllocationThreshold {
            let notice = {
                let mut state = self.budget.usage.lock().unwrap_or_else(|e| e.into_inner());
                state.allocation_refused += 1;
                state.notice(DOMAINS)
            };
            let opaque = self.budget.opaque_native.load(Ordering::Relaxed);
            if !opaque {
                ALLOCATION_REFUSED.fetch_add(1, Ordering::Relaxed);
            }
            if notice {
                isocast_diagnostics::output::deferred(
                    "error",
                    module_path!(),
                    format!(
                        "frame budget {}: native pool exhausted (opaque native ownership: {})",
                        self.budget.id, opaque
                    ),
                );
            }
            return Ok(None);
        }
        let Some(buffer) = NonNull::new(buffer).filter(|_| status == kCVReturnSuccess) else {
            bail!("could not get a frame from the pool (CoreVideo error {status})");
        };
        let frame = PixelBuffer(unsafe { CFRetained::from_raw(buffer) }, lease);
        self.check_flush();
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::FramePool as _;

    #[test]
    fn black_is_black_at_either_depth() {
        for (format, samples) in [
            (
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                [[16, 16], [128, 128]],
            ),
            (
                kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
                [[0, 0x10], [0, 0x80]],
            ),
        ] {
            let mut pool = FramePool::with_format(16, 16, format).unwrap();
            let frame = pool.black().unwrap().unwrap();
            assert_eq!(CVPixelBufferGetPixelFormatType(&frame.0), format);
            let _lock = Locked::new(&frame.0, CVPixelBufferLockFlags::ReadOnly).unwrap();
            for (plane, sample) in samples.into_iter().enumerate() {
                let base = CVPixelBufferGetBaseAddressOfPlane(&frame.0, plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&frame.0, plane);
                for row in [0, 16 / (plane + 1) - 1] {
                    // SAFETY: the first 16 bytes of a row of the locked plane.
                    let row = unsafe { slice::from_raw_parts(base.add(row * stride), 16) };
                    assert!(row.chunks(2).all(|pair| pair == sample), "{plane}: {row:?}");
                }
            }
        }
        assert!(FramePool::new(16, 16).unwrap().black().is_err());
    }

    #[test]
    fn ordinary_clones_do_not_wait_for_the_ledger() {
        let mut pool = FramePool::new(64, 64).unwrap();
        let frame = pool.take().unwrap().unwrap();
        let other = frame.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let locked = pool.budget.usage.lock().unwrap();
        let thread = std::thread::spawn(move || {
            for _ in 0..1000 {
                drop(other.clone());
            }
            drop(other);
            tx.send(()).unwrap();
        });
        let finished = rx.recv_timeout(Duration::from_secs(2));
        drop(locked);
        thread.join().unwrap();
        assert!(
            finished.is_ok(),
            "ordinary clones blocked on budget accounting"
        );
        drop(frame);
        assert!(pool.budget.usage.lock().unwrap().frames.is_empty());
    }

    #[test]
    fn shared_deliveries_count_one_buffer() {
        let mut pool = FramePool::new(64, 64).unwrap();
        let frame = pool.take().unwrap().unwrap();
        let recording = frame.retain(FrameUse::Recording).unwrap();
        let another_file = frame.retain(FrameUse::Recording).unwrap();
        let live = frame.retain(FrameUse::Auxiliary).unwrap();
        let clone = live.clone();
        {
            let state = pool.budget.usage.lock().unwrap();
            assert_eq!(state.used, [1, 1, 1, 0, 0]);
            assert_eq!(state.frames.len(), 1);
        }
        drop((frame, recording, live));
        assert_eq!(pool.budget.usage.lock().unwrap().used, [0, 1, 1, 0, 0]);
        drop((another_file, clone));
        assert!(pool.budget.usage.lock().unwrap().frames.is_empty());
    }

    #[test]
    fn decoder_samples_of_one_native_buffer_share_a_charge() {
        let mut pool = FramePool::new(64, 64).unwrap();
        let frame = pool.take().unwrap().unwrap();
        let decoder = Budget::new("decoder", (64, 64), kCVPixelFormatType_32BGRA);
        let a = decoder.wrap(frame.0.clone()).unwrap();
        let b = decoder.wrap(frame.0.clone()).unwrap();
        let first = a.retain(FrameUse::Recording).unwrap();
        let second = b.retain(FrameUse::Recording).unwrap();
        drop((a, b));
        assert_eq!(decoder.usage.lock().unwrap().used, [0, 1, 0, 0, 0]);
        assert_eq!(decoder.usage.lock().unwrap().frames.len(), 1);
        drop((first, second));
        assert!(decoder.usage.lock().unwrap().frames.is_empty());
    }

    #[test]
    fn auxiliary_cannot_spend_recording_or_production_reserves() {
        let mut pool = FramePool::new(64, 64).unwrap();
        let mut auxiliary = Vec::new();
        for _ in 0..LIMITS[2] {
            let frame = pool.take().unwrap().unwrap();
            auxiliary.push(frame.retain(FrameUse::Auxiliary).unwrap());
        }
        let mut streaming = Vec::new();
        for _ in 0..LIMITS[4] {
            let frame = pool.take().unwrap().unwrap();
            assert!(frame.retain(FrameUse::Auxiliary).is_none());
            streaming.push(frame.retain(FrameUse::Streaming).unwrap());
        }
        let mut recording = Vec::new();
        for _ in 0..LIMITS[1] {
            let frame = pool.take().unwrap().unwrap();
            assert!(frame.retain(FrameUse::Auxiliary).is_none());
            assert!(frame.retain(FrameUse::Streaming).is_none());
            recording.push(frame.retain(FrameUse::Recording).unwrap());
        }
        let production: Vec<_> = (0..LIMITS[0])
            .map(|_| pool.take().unwrap().unwrap())
            .collect();
        // A file stall cannot consume the protected render-input window.
        // Reuse production pictures to acquire distinct composition permits,
        // then release the temporary production references for more pictures.
        drop(production);
        let mut composition = Vec::new();
        for _ in 0..LIMITS[3] {
            let frame = pool.take().unwrap().unwrap();
            assert!(frame.retain(FrameUse::Recording).is_none());
            composition.push(frame.retain(FrameUse::Composition).unwrap());
        }
        let production: Vec<_> = (0..LIMITS[0])
            .map(|_| pool.take().unwrap().unwrap())
            .collect();
        assert!(pool.take().unwrap().is_none());
        {
            let state = pool.budget.usage.lock().unwrap();
            assert_eq!(state.used, LIMITS);
            assert_eq!(state.frames.len(), MAX_FRAMES_IN_FLIGHT as usize);
            assert_eq!(state.allocation_refused, 0);
        }
        // Repeating an already permitted picture always succeeds, even full.
        assert!(recording[0].retain(FrameUse::Recording).is_some());
        assert!(auxiliary[0].retain(FrameUse::Auxiliary).is_some());
        assert!(streaming[0].retain(FrameUse::Streaming).is_some());
        drop((production, recording, auxiliary, composition, streaming));
        assert!(pool.budget.usage.lock().unwrap().frames.is_empty());
        assert!(pool.take().unwrap().is_some());
    }

    #[test]
    fn decoder_reorder_shares_a_bounded_production_reserve() {
        let decoder = Budget::with_decoder_reorder("decoder", (64, 64), 0, 4);
        let mut frames: Vec<_> = (0..LIMITS[0] + 4)
            .map(|_| decoder.acquire(None, false, None).unwrap())
            .collect();
        assert_eq!(decoder.usage.lock().unwrap().used[0], 12);
        assert!(decoder.acquire(None, false, None).is_none());
        drop(frames.pop());
        assert!(decoder.acquire(None, false, None).is_some());
        assert_eq!(decoder.physical_limit(), MAX_FRAMES_IN_FLIGHT as usize + 4);
        for (domain, limit) in LIMITS.iter().enumerate().skip(1) {
            assert_eq!(decoder.limit(domain), *limit);
        }
    }

    #[test]
    fn native_callbacks_keep_and_retire_shared_frames_once() {
        let mut pool = FramePool::new(64, 64).unwrap();
        let frame = pool
            .take()
            .unwrap()
            .unwrap()
            .retain(FrameUse::Recording)
            .unwrap();
        let native = NativeFrames::default();
        let a = native.insert(frame.clone(), 1);
        let b = native.insert(frame.clone(), 2);
        drop(frame);
        assert_eq!(pool.budget.usage.lock().unwrap().used, [0, 1, 0, 0, 0]);
        drop(native.take(a).unwrap());
        assert!(native.take(a).is_none());
        assert_eq!(pool.budget.usage.lock().unwrap().used, [0, 1, 0, 0, 0]);
        drop(native.drain());
        assert!(native.take(b).is_none());
        assert!(pool.budget.usage.lock().unwrap().frames.is_empty());
    }

    #[test]
    fn isolation_preserves_bgra_and_eight_and_ten_bit_planes() {
        for format in [
            kCVPixelFormatType_32BGRA,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
        ] {
            let mut source_pool = FramePool::with_format(64, 64, format).unwrap();
            let source = source_pool.take().unwrap().unwrap();
            let locked = Locked::new(&source.0, CVPixelBufferLockFlags(0)).unwrap();
            let planes = CVPixelBufferGetPlaneCount(&source.0);
            for plane in 0..planes.max(1) {
                let (base, stride, height) = if planes == 0 {
                    (
                        CVPixelBufferGetBaseAddress(&source.0),
                        CVPixelBufferGetBytesPerRow(&source.0),
                        64,
                    )
                } else {
                    (
                        CVPixelBufferGetBaseAddressOfPlane(&source.0, plane),
                        CVPixelBufferGetBytesPerRowOfPlane(&source.0, plane),
                        CVPixelBufferGetHeightOfPlane(&source.0, plane),
                    )
                };
                // Locked native storage; the whole plane includes padding.
                unsafe { ptr::write_bytes(base.cast::<u8>(), 0x5a + plane as u8, stride * height) };
            }
            drop(locked);
            let mut target_pool = None;
            let target = FramePool::copy(&mut target_pool, &source.0)
                .unwrap()
                .unwrap();
            assert_eq!(CVPixelBufferGetPixelFormatType(&target.0), format);
            let _locked = Locked::new(&target.0, CVPixelBufferLockFlags::ReadOnly).unwrap();
            let row = if format == kCVPixelFormatType_32BGRA {
                256
            } else if format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                || format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            {
                64
            } else {
                128
            };
            for plane in 0..planes.max(1) {
                let (base, stride, height) = if planes == 0 {
                    (
                        CVPixelBufferGetBaseAddress(&target.0),
                        CVPixelBufferGetBytesPerRow(&target.0),
                        64,
                    )
                } else {
                    (
                        CVPixelBufferGetBaseAddressOfPlane(&target.0, plane),
                        CVPixelBufferGetBytesPerRowOfPlane(&target.0, plane),
                        CVPixelBufferGetHeightOfPlane(&target.0, plane),
                    )
                };
                for y in 0..height {
                    // Locked storage, reading only the active bytes of each row.
                    let bytes =
                        unsafe { slice::from_raw_parts(base.cast::<u8>().add(y * stride), row) };
                    assert!(bytes.iter().all(|b| *b == 0x5a + plane as u8));
                }
            }
        }
    }

    #[test]
    fn adopt_or_copy_borrows_across_domains_and_spills_at_watermark() {
        let mut src_pool = FramePool::ycbcr(32, 32).unwrap();
        let s1 = src_pool.take().unwrap().unwrap();
        let s2 = src_pool.take().unwrap().unwrap();
        let s3 = src_pool.take().unwrap().unwrap();
        s2.0.remove_all_attachments();
        let borrowed = Arc::new(AtomicUsize::new(0));
        let mut pool = None;

        let p1 = FramePool::adopt_or_copy(&mut pool, &s1.0, &borrowed, 2)
            .unwrap()
            .unwrap();
        assert!(matches!(p1, PreparedFrame::Borrowed(_)));
        let f1 = p1.finish(&s1.0).unwrap();
        assert!(ptr::eq(&*f1.0, &*s1.0));
        let f1_rec = f1.retain(FrameUse::Recording).unwrap();
        drop(f1);
        assert_eq!(borrowed.load(Ordering::Acquire), 1, "retained by Recording");

        let p2 = FramePool::adopt_or_copy(&mut pool, &s2.0, &borrowed, 2)
            .unwrap()
            .unwrap();
        assert!(matches!(p2, PreparedFrame::Borrowed(_)));
        let f2 = p2.finish(&s2.0).unwrap();
        assert!(ptr::eq(&*f2.0, &*s2.0));
        assert_eq!(borrowed.load(Ordering::Acquire), 2);
        assert_eq!(
            pool.as_ref()
                .unwrap()
                .budget
                .usage
                .lock()
                .unwrap()
                .pool_live,
            0
        );

        let p3 = FramePool::adopt_or_copy(&mut pool, &s3.0, &borrowed, 2)
            .unwrap()
            .unwrap();
        assert!(matches!(p3, PreparedFrame::Copy(_)));
        let f3 = p3.finish(&s3.0).unwrap();
        assert_ne!(
            CVPixelBufferGetIOSurface(Some(&f3.0)).unwrap().id(),
            CVPixelBufferGetIOSurface(Some(&s3.0)).unwrap().id()
        );
        assert_eq!(borrowed.load(Ordering::Acquire), 2);

        drop(f1_rec);
        assert_eq!(borrowed.load(Ordering::Acquire), 1);
        drop((f2, f3));
        assert_eq!(borrowed.load(Ordering::Acquire), 0);

        // `max_borrowed == 0` forces a copy (used when callers must mutate
        // `ShouldPropagate` attachments without touching the source IOSurface).
        let forced = FramePool::adopt_or_copy(&mut pool, &s1.0, &borrowed, 0)
            .unwrap()
            .unwrap();
        assert!(matches!(forced, PreparedFrame::Copy(_)));
        assert_eq!(borrowed.load(Ordering::Acquire), 0);
        drop(forced);

        // An unbacked CVPixelBuffer must spill to a copy even below watermark.
        let mut raw = ptr::null_mut();
        let status = unsafe {
            objc2_core_video::CVPixelBufferCreate(
                None,
                16,
                16,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        let unbacked = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
        let mut bgra_pool = None;
        let p4 = FramePool::adopt_or_copy(&mut bgra_pool, &unbacked, &borrowed, 2)
            .unwrap()
            .unwrap();
        assert!(matches!(p4, PreparedFrame::Copy(_)));
        assert_eq!(borrowed.load(Ordering::Acquire), 0);
    }

    #[test]
    fn draw_unlocks_on_panic_and_wrap_uses_condvar_deadline() {
        let mut pool = FramePool::scratch_bgra(16, 16, 1).unwrap();
        assert_eq!(pool.budget.physical_limit(), 1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = pool.draw(&mut |_, _| panic!("draw panic"));
        }));
        assert!(panicked.is_err());
        assert!(pool.budget.usage.lock().unwrap().frames.is_empty());
        let sample = pool
            .draw(&mut |bytes, _| bytes.fill(0x22))
            .unwrap()
            .unwrap();
        assert!(sample.retain(FrameUse::Auxiliary).is_none());
        assert!(sample.retain(FrameUse::Streaming).is_none());
        assert!(pool.take().unwrap().is_none());
        {
            let _ro = Locked::new(&sample.0, CVPixelBufferLockFlags::ReadOnly).unwrap();
        }

        let decoder = Budget::new("decoder", (16, 16), kCVPixelFormatType_32BGRA);
        let mut held: Vec<_> = (0..LIMITS[0])
            .map(|_| decoder.acquire(None, false, None).unwrap())
            .collect();
        let start = Instant::now();
        assert!(
            decoder
                .wrap_timeout(sample.0.clone(), Duration::from_millis(60))
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(2));

        let dec = decoder.clone();
        let shared = sample.clone();
        let waiter = std::thread::spawn(move || {
            // Capture the `Send` wrapper rather than disjoint field `shared.0`.
            let frame: &PixelBuffer = &shared;
            dec.wrap(frame.0.clone()).is_ok()
        });
        std::thread::sleep(Duration::from_millis(20));
        let released = Instant::now();
        drop(held.pop());
        assert!(waiter.join().unwrap());
        assert!(released.elapsed() < Duration::from_millis(800));
        drop(held);
    }

    #[test]
    fn native_pool_is_tighter_and_flush_and_jpeg_nan_work() {
        let mut src = FramePool::ycbcr(64, 64).unwrap();
        let burst: Vec<_> = (0..6).map(|_| src.black().unwrap().unwrap()).collect();
        let mut native = None;
        let copied = FramePool::copy_native(&mut native, &burst[0].0)
            .unwrap()
            .unwrap();
        assert_eq!(
            native.as_ref().unwrap().budget.physical_limit(),
            NATIVE_MAX_FRAMES as usize
        );
        drop(copied);

        for (width, quality) in [
            (Some(64), f32::NAN),
            (Some(48), f32::INFINITY),
            (Some(32), -0.5),
            (Some(16), 1.5),
        ] {
            let (bytes, w, h) = crate::jpeg::encode(&burst[0], width, quality).unwrap();
            assert_eq!(Some(w), width);
            assert_eq!(w, h);
            assert!(bytes.starts_with(&[0xff, 0xd8]));
        }

        drop(burst);
        src.budget
            .maybe_flush(Instant::now() + FLUSH_INTERVAL + Duration::from_millis(10));
        let state = src.budget.usage.lock().unwrap();
        assert_eq!(state.pool_live, 0);
        assert_eq!(state.pool_high_water, 0);
        assert!(state.last_flush.is_some());
    }

    #[test]
    fn ycbcr_10bit_pool_creates_tagged_x420_iosurface_and_encodes_jpeg() {
        use isocast_engine::Platform as _;
        use objc2_core_video::CVAttachmentMode;

        let platform = crate::MacPlatform;
        assert!(platform.ycbcr_frame_pool_10bit(63, 64).unwrap().is_none());
        assert!(platform.ycbcr_frame_pool_10bit(64, 63).unwrap().is_none());
        assert!(platform.ycbcr_frame_pool_10bit(0, 64).unwrap().is_none());
        let mut pool = platform.ycbcr_frame_pool_10bit(64, 64).unwrap().unwrap();
        let frame = pool.take().unwrap().unwrap();

        assert_eq!(
            CVPixelBufferGetPixelFormatType(&frame.0),
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        );
        let surface = CVPixelBufferGetIOSurface(Some(&frame.0)).expect("IOSurface-backed");
        assert_eq!(
            surface.pixel_format(),
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        );
        assert_eq!(CVPixelBufferGetPlaneCount(&frame.0), 2);
        assert_eq!(
            (
                CVPixelBufferGetWidthOfPlane(&frame.0, 0),
                CVPixelBufferGetHeightOfPlane(&frame.0, 0),
            ),
            (64, 64)
        );
        assert_eq!(
            (
                CVPixelBufferGetWidthOfPlane(&frame.0, 1),
                CVPixelBufferGetHeightOfPlane(&frame.0, 1),
            ),
            (32, 32)
        );
        assert!(CVPixelBufferGetBytesPerRowOfPlane(&frame.0, 0) >= 128);
        assert!(CVPixelBufferGetBytesPerRowOfPlane(&frame.0, 1) >= 128);

        // Fill with 10-bit video-range black without stripping pool tags.
        {
            let _lock = Locked::new(&frame.0, CVPixelBufferLockFlags(0)).unwrap();
            for (plane, code) in [(0, 64u16 << 6), (1, 512u16 << 6)] {
                let base = CVPixelBufferGetBaseAddressOfPlane(&frame.0, plane).cast::<u8>();
                let len = CVPixelBufferGetBytesPerRowOfPlane(&frame.0, plane)
                    * CVPixelBufferGetHeightOfPlane(&frame.0, plane);
                let bytes = unsafe { slice::from_raw_parts_mut(base, len) };
                bytes.as_chunks_mut::<2>().0.fill(code.to_le_bytes());
            }
        }

        let mut native = None;
        let copied = FramePool::copy_native(&mut native, &frame.0)
            .unwrap()
            .unwrap();
        assert_eq!(
            CVPixelBufferGetPixelFormatType(&copied.0),
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        );
        // SAFETY: exported keys/values are CFStrings and mode is a valid out pointer.
        unsafe {
            for (key, expected) in [
                (
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
                (
                    kCVImageBufferYCbCrMatrixKey,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ] {
                for buf in [&frame, &copied] {
                    let mut mode = CVAttachmentMode::ShouldNotPropagate;
                    let value = buf
                        .0
                        .attachment(key, &mut mode)
                        .expect("Rec. 709 attachment")
                        .downcast::<CFString>()
                        .unwrap();
                    assert_eq!(value.to_string(), expected.to_string());
                    assert_eq!(mode, CVAttachmentMode::ShouldPropagate);
                }
            }
        }

        let (jpeg, w, h) = crate::jpeg::encode(&frame, Some(32), 0.8).unwrap();
        assert_eq!((w, h), (32, 32));
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
    }
}
