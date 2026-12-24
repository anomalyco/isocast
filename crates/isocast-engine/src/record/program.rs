//! The program: the scene on air, composited on the GPU at the canvas
//! rate, with transitions between scenes.
//!
//! It draws compiled scenes (from the scene thread, adopted when their
//! version changes). Each frame it takes each source's newest frame; if
//! none is new, nothing animates and nothing changed, it sends the last
//! frame again instead of drawing it. Otherwise it rewrites only the draw
//! records that changed (by a source's picture, a show or hide transition,
//! or an animation at the tick's time) and encodes the draw list with
//! cached bind groups, so a frame costs the same CPU however many items
//! the scene has.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use isocast_protocol::zoom::ZoomedItem;
use isocast_protocol::{
    Crop, Filter, FilterKind, ItemTransition, MatteLayout, Stinger, TransitionKind,
};

use super::scenes::{MaskUse, ProgramScenes};
use super::{Changing, OnAir};
use crate::compiled::{CompiledScenes, LaidOut, NodeId};
use crate::draw_list::DrawList;
use crate::filter::{Filters, MaskKey};
use crate::gpu::{FrameImporter, Gpu, GpuFrame, InFlight, PendingFrame};
use crate::render::{Affine, Layer, Rect, Renderer};
use crate::scene::ItemLook;
use crate::source::FrameSlot;
use crate::temporal::{GpuRingFrame, TemporalItemState, TemporalRings};
use crate::transition::{self, Overlay, Transitions, stinger_id};
use crate::ycbcr::ToYCbCr;
use crate::zoom::Zooming;
use crate::{EncoderFrameFormat, FramePool, Platform, Time};

/// What a frame is drawn for: the program, or studio mode's preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Feed {
    Program = 0,
    Preview = 1,
}

/// Which output pictures a [`Compositor::draw_program`] tick should produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DrawOutputs {
    pub(super) rgb: bool,
    pub(super) ycbcr: bool,
    pub(super) ten_bit: bool,
}

/// Whether a cached frame's outputs satisfy `wanted` on an unchanged scene.
pub(super) fn outputs_reusable(shown: DrawOutputs, wanted: DrawOutputs) -> bool {
    (!wanted.rgb || shown.rgb)
        && (!wanted.ycbcr || (shown.ycbcr && shown.ten_bit == wanted.ten_bit))
}

/// Optional encoder frame and optional BGRA monitor picture.
type FramePair<F> = (Option<F>, Option<F>);

/// The encoder frame and BGRA monitor picture, and whether they were reused.
type Drawn<F> = (PendingFrame<(F, Option<F>)>, bool);

/// [`Compositor::draw_program`]'s optional encoder and RGB frames, and whether
/// they were reused.
type ProgramDrawn<F> = (PendingFrame<FramePair<F>>, bool);

/// Output frames and encoded commands ready for `in_flight.submit`.
type Prepared<F> = (Option<F>, Option<F>, wgpu::CommandEncoder);

/// A temporal item's bound source id and playback cursor.
type TemporalEntry = (Arc<str>, TemporalItemState<GpuRingFrame>);

pub(super) struct Compositor<P: Platform> {
    platform: P,
    gpu: Gpu,
    renderer: Renderer,
    importer: P::Importer,
    /// The canvas the scene is drawn on, then converted into a frame.
    picture: wgpu::Texture,
    /// With no monitor, keep drawing into one private texture instead of
    /// cycling native BGRA buffers that nobody will read.
    private_picture: wgpu::Texture,
    picture_view: wgpu::TextureView,
    /// The conversion to Y'CbCr, if the platform's encoders take Y'CbCr
    /// (see [`Platform::encoder_frame_format`]); `None` when they take
    /// the BGRA canvas as drawn.
    to_ycbcr: Option<ToYCbCr>,
    /// What the conversion reads: `picture`.
    picture_bound: Option<wgpu::BindGroup>,
    /// The program's frames, handed to its outputs (encoders take them as
    /// they are): Y'CbCr the canvas is converted into (allocated lazily on the
    /// first Y'CbCr draw), or with no conversion BGRA frames the canvas is
    /// drawn into directly.
    pool: Option<P::FramePool>,
    /// Lazy 10-bit 4:2:0 Y'CbCr pool (`x420` / P010), used while a 10-bit
    /// recording encoder is active and supported by both GPU and platform.
    pool_10: Option<P::FramePool>,
    /// Remembered once 10-bit Y'CbCr output is known unavailable for this
    /// compositor so draws fall back to 8-bit without retrying every tick.
    ten_bit_unavailable: bool,
    /// The actual BGRA canvas, handed to monitors without a YUV round trip.
    rgb_pool: P::FramePool,
    pictures: Vec<(
        wgpu::Texture,
        wgpu::TextureView,
        Option<wgpu::BindGroup>,
        u64,
    )>,
    canvas: (u32, u32),
    /// Raster size; scene monitors keep the layout's coordinates but draw
    /// directly into the viewer's smaller picture.
    size: (u32, u32),
    /// The scenes it draws, as last adopted.
    inputs: Option<Arc<ProgramScenes<P::Frame>>>,
    list: Option<DrawList>,
    /// Each compiled source's newest frame (by source index), repeated
    /// until a newer one arrives.
    frames: Vec<Option<SourceFrame<P::Frame>>>,
    /// A refused replacement must release the persistent input owners at
    /// the next batch boundary, never in the middle of queued mask work.
    evict_inputs: [bool; 2],
    input_refused: bool,
    /// The sources the frame being drawn shows (source indexes).
    needed: Vec<u32>,
    /// The sources each feed last needed, so Studio Mode does not evict the
    /// other feed's auxiliary inputs on alternating ticks.
    needed_by_feed: [Vec<u32>; 2],
    /// Their frames' times, to compare with those a feed last drew.
    seen: Vec<(u32, Time)>,
    /// Sampled temporal item timestamps for the frame being drawn.
    temporal_seen: Vec<(u32, Option<Time>)>,
    /// Scratch list of active scenes (and their nested scenes) for the draw.
    active_scenes: Vec<usize>,
    /// What each feed drew last, to send again while nothing changes.
    shown: [Shown<P::Frame>; 2],
    /// Views of the frames the canvas is converted into, by their luma
    /// texture (frame pools recycle a few), and when each was last used.
    targets: Vec<(wgpu::Texture, wgpu::TextureView, wgpu::TextureView, u64)>,
    /// Draw count when `targets` was last swept for expired entries.
    targets_pruned_at: u64,
    /// Canvases for the two scenes of a transition, made on first use.
    scratch: Option<[(wgpu::Texture, wgpu::TextureView); 2]>,
    filters: Filters,
    /// Transition pipelines and WGSL cache, built lazily so multiview tiles,
    /// scene virtual cameras, and single-scene setups skip compiling them.
    transitions: Option<Transitions>,
    /// The stinger video playing, if one is.
    stinger: Option<Playing>,
    /// Canvases for a stinger's picture and (only when used) matte, made on
    /// first use and released once no stinger is active.
    overlays: [Option<wgpu::Texture>; 2],
    /// Items being shown or hidden with a transition, by node.
    items: HashMap<NodeId, ItemChange>,
    /// Their looks at the frame being drawn.
    looks: Vec<(NodeId, ItemLook)>,
    /// The sources zoomed to the mouse in the frame being drawn, and as of
    /// when: the pointer goes with the pictures it is in.
    zooming: Vec<Zooming>,
    zoomed_at: Time,
    /// What is on air, as the program last published it.
    on_air: OnAirKey,
    /// Draws in the last frame drawn.
    draws: u32,
    /// Frames drawn, for letting go of unused target views.
    count: u64,
    /// Each compiled source's picture size, if told to the scene thread
    /// because layout took it to be another (by source index).
    told: Vec<Option<(u32, u32)>>,
    /// Pictures of another size than layout took them to be, not yet told.
    resized: Vec<(Arc<str>, (u32, u32))>,
    /// When the engine's clock started (animations on the `clock` clock
    /// run from it).
    epoch: Time,
    /// The scenes each feed shows (the one on air and the one a transition
    /// changes from), by id, and when it started showing each: animations
    /// on the `on_air` clock run from it.
    starts: [Vec<(Arc<str>, Time)>; 2],
    /// Animated properties evaluated for the last frame drawn.
    animated: u32,
    /// Which sources' pictures changed in the frame being drawn (by source
    /// index), for the sources they mask.
    remade: Vec<bool>,
    /// Scenes drawn as masks for the frame being drawn (scene indexes).
    mask_scenes: Vec<u32>,
    in_flight: InFlight,
    protected_inputs: bool,
    /// Last frames for video sources kept alive only by exiting items.
    ghost_frames: HashMap<Arc<str>, GhostFrame<P::Frame>>,
    /// Upper bound on when every currently active `exit` animation (including
    /// in off-air scenes) has finished, so expired exits can be freed globally.
    exits_until: Option<Time>,
    /// Stateful, interruptible tracker for `move` transitions.
    move_tracker: transition::MoveTracker,
    /// Tracks whether the outgoing scene canvas was frozen on tick 0.
    freeze_gate: transition::FreezeGate,
    /// Frozen outgoing layer frames for `move` with `freeze_before = true`,
    /// indexed by outgoing layer slot so keyless items never collide.
    frozen_move: Option<FrozenMove>,
    /// Opt-in per-source GPU frame ring buffers (empty unless `history_frames > 0`).
    temporal_rings: TemporalRings,
    /// Per-(feed, item) temporal playback cursors and frozen frames, paired
    /// with the source id they were sampled from.
    temporal_items: HashMap<(Feed, NodeId), TemporalEntry>,
    /// True for scene-monitor tiles created via [`Compositor::with_size`].
    is_tile: bool,
    /// The scene id a covered program without a cover scene is "on": none's.
    black: Arc<str>,
    /// MAX on the safe scene, otherwise the earliest admissible screen capture.
    cover_until: Time,
}

/// Frozen outgoing layer frames captured on tick 0 of a `move` transition
/// with `freeze_before = true`.
struct FrozenMove {
    began: Time,
    frames: Vec<(transition::Identity, Option<GpuFrame>)>,
}

/// A source's newest frame, as drawn.
struct SourceFrame<F> {
    /// The frame, kept so its surface isn't reused while it is drawn.
    _frame: F,
    auxiliary: bool,
    at: Time,
    /// As imported, and after the source's filters.
    imported: GpuFrame,
    picture: GpuFrame,
    /// What samples `picture`.
    group: wgpu::BindGroup,
    /// Its textures stay the same for its surface, so its bind group can
    /// be kept.
    cached: bool,
    /// Carried over from scenes adopted before: its filters may have
    /// changed, so `picture` is made again.
    stale: bool,
    /// Presentation tick when `picture` was last run through filters.
    filtered_at: Time,
}

/// Retained state for a video source removed from `compiled.sources` while an
/// exiting item still references it.
struct GhostFrame<F> {
    frame: Option<SourceFrame<F>>,
    /// Hold `frame` without refreshing raw frames from `inputs.all` (set for
    /// filtered sources, and after a slot swap or screen-edge clear).
    hold_only: bool,
    /// Capture slot the ghost came from, to detect slot swaps.
    slot: Option<Arc<FrameSlot<F>>>,
}

/// What a feed drew last.
struct Shown<F> {
    frame: Option<PendingFrame<FramePair<F>>>,
    /// The RGB picture before conversion, for an interrupted transition.
    picture: Option<wgpu::Texture>,
    /// A blend is never a reusable still of its destination.
    changing: bool,
    rgb: bool,
    /// Whether `frame` carries an encoder-ready picture (Y'CbCr when
    /// converting, or the direct BGRA canvas when not).
    ycbcr: bool,
    /// Whether `frame`'s Y'CbCr picture is 10-bit (`x420` / P010).
    ten_bit: bool,
    version: u64,
    scene: Option<usize>,
    generation: u64,
    seen: Vec<(u32, Time)>,
    temporal_seen: Vec<(u32, Option<Time>)>,
}

impl<F> Default for Shown<F> {
    fn default() -> Self {
        Self {
            frame: None,
            picture: None,
            changing: false,
            rgb: false,
            ycbcr: false,
            ten_bit: false,
            version: 0,
            scene: None,
            generation: 0,
            seen: Vec::new(),
            temporal_seen: Vec::new(),
        }
    }
}

/// What the program shows, as far as which sources are on air goes.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct OnAirKey {
    version: u64,
    scene: Option<usize>,
    from: Option<usize>,
    stinger: Option<Time>,
    exits: u64,
    known: bool,
}

/// An item's show or hide transition under way.
struct ItemChange {
    /// The scene containing the item (index in `CompiledScenes::list`).
    scene: usize,
    /// The source it shows (an index), whose frames it still needs while
    /// hiding.
    source: Option<u32>,
    showing: bool,
    began: Time,
    transition: ItemTransition,
}

impl ItemChange {
    fn progress(&self, at: Time) -> f32 {
        let duration = f64::from(self.transition.duration_ms.max(1)) / 1000.0;
        (at.saturating_since(self.began).as_secs_f64() / duration) as f32
    }
}

/// A stinger's video playing for a transition.
struct Playing {
    /// Its source id.
    id: String,
    /// The switch it plays for.
    began: Time,
    /// When it came on air, which its video's start is placed at.
    since: Time,
}

/// Owned by one canvas, never shared between canvases. Prepare these shader
/// families concurrently with its picture pipelines only for hardware FXC.
/// Join on both success and loss before publishing a GPU.
#[cfg(windows)]
pub(crate) struct CanvasPasses {
    filters: Filters,
    transitions: Transitions,
}

#[cfg(windows)]
impl CanvasPasses {
    pub(crate) fn alongside<T>(gpu: &Gpu, picture: impl FnOnce() -> T) -> (T, Self) {
        let format = wgpu::TextureFormat::Bgra8Unorm;
        if !gpu.concurrent_pipeline_builds() {
            let result = picture();
            let filters = Filters::new(gpu, format, true);
            let transitions = Transitions::new(gpu, format);
            return (
                result,
                Self {
                    filters,
                    transitions,
                },
            );
        }
        std::thread::scope(|scope| {
            let filters = scope.spawn(move || Filters::new(gpu, format, true));
            let transitions = scope.spawn(move || Transitions::new(gpu, format));
            let result = picture();
            (
                result,
                Self {
                    filters: filters
                        .join()
                        .unwrap_or_else(|p| std::panic::resume_unwind(p)),
                    transitions: transitions
                        .join()
                        .unwrap_or_else(|p| std::panic::resume_unwind(p)),
                },
            )
        })
    }
}

impl<P: Platform> Compositor<P> {
    pub(super) fn new(platform: &P, canvas: (u32, u32)) -> Result<Self> {
        #[cfg(windows)]
        let gpu = Gpu::for_compositor(platform)?;
        #[cfg(not(windows))]
        let gpu = Gpu::dedicated(platform)?;
        Self::with_gpu(platform, canvas, gpu)
    }

    /// A compositor drawing on `gpu`, shared with others (the scene feeds'
    /// compositors, one per watched scene, share one device).
    pub(super) fn with_gpu(platform: &P, canvas: (u32, u32), gpu: Gpu) -> Result<Self> {
        Self::build(platform, canvas, canvas, gpu, false)
    }

    pub(super) fn with_size(
        platform: &P,
        canvas: (u32, u32),
        size: (u32, u32),
        gpu: Gpu,
    ) -> Result<Self> {
        Self::build(platform, canvas, size, gpu, true)
    }

    fn build(
        platform: &P,
        canvas: (u32, u32),
        size: (u32, u32),
        gpu: Gpu,
        is_tile: bool,
    ) -> Result<Self> {
        // DX12 compiles these independent shader families at pipeline creation.
        // Overlap that startup work for program canvases, while scene-monitor
        // tiles skip `Transitions` and leave `gpu.first_canvas` for the program.
        #[cfg(windows)]
        let (renderer, mut filters, transitions) = if is_tile {
            let renderer = Renderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm);
            let filters = Filters::new(&gpu, renderer.format(), true);
            (renderer, filters, None)
        } else {
            let picture = || Renderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm);
            let prepared = gpu.first_canvas.lock().take();
            let (renderer, passes) = match prepared {
                Some(passes) => (picture(), passes),
                None => CanvasPasses::alongside(&gpu, picture),
            };
            (renderer, passes.filters, Some(passes.transitions))
        };
        #[cfg(not(windows))]
        let (renderer, mut filters, transitions) = {
            let renderer = Renderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm);
            let filters = Filters::new(&gpu, renderer.format(), true);
            (renderer, filters, None)
        };
        filters.use_masks(true);
        #[cfg(windows)]
        let _span = isocast_diagnostics::gpu_startup_span("canvas.outputs");
        let importer = platform.frame_importer(&gpu)?;
        let (pool, to_ycbcr) = match platform.encoder_frame_format() {
            // Allocate the Y'CbCr pool lazily on the first draw with a Y'CbCr
            // consumer, so RGB-only previews and scene tiles skip it.
            EncoderFrameFormat::Ycbcr => (None, Some(ToYCbCr::new(&gpu))),
            EncoderFrameFormat::Bgra => (Some(platform.frame_pool(size.0, size.1)?), None),
        };
        let rgb_pool = platform.frame_pool(size.0, size.1)?;
        let picture = crate::scene::canvas_texture(&gpu, renderer.format(), size)?;
        let picture_view = picture.create_view(&Default::default());
        let picture_bound = bind(&gpu, to_ycbcr.as_ref(), &picture);
        Ok(Self {
            platform: platform.clone(),
            gpu,
            renderer,
            importer,
            private_picture: picture.clone(),
            picture,
            picture_view,
            to_ycbcr,
            picture_bound,
            pool,
            pool_10: None,
            ten_bit_unavailable: false,
            rgb_pool,
            pictures: Vec::new(),
            canvas,
            size,
            inputs: None,
            list: None,
            frames: Vec::new(),
            evict_inputs: [false; 2],
            input_refused: false,
            needed: Vec::new(),
            needed_by_feed: Default::default(),
            seen: Vec::new(),
            temporal_seen: Vec::new(),
            active_scenes: Vec::new(),
            shown: Default::default(),
            targets: Vec::new(),
            targets_pruned_at: 0,
            scratch: None,
            filters,
            transitions,
            stinger: None,
            overlays: [None, None],
            items: HashMap::new(),
            looks: Vec::new(),
            zooming: Vec::new(),
            zoomed_at: Time::from_nanos(0),
            on_air: OnAirKey::default(),
            draws: 0,
            count: 0,
            told: Vec::new(),
            resized: Vec::new(),
            epoch: Time::from_nanos(0),
            starts: Default::default(),
            animated: 0,
            remade: Vec::new(),
            mask_scenes: Vec::new(),
            in_flight: InFlight::default(),
            protected_inputs: false,
            ghost_frames: HashMap::new(),
            exits_until: None,
            move_tracker: transition::MoveTracker::default(),
            freeze_gate: transition::FreezeGate::default(),
            frozen_move: None,
            temporal_rings: TemporalRings::new(),
            temporal_items: HashMap::new(),
            is_tile,
            black: "".into(),
            cover_until: Time::from_nanos(i64::MIN),
        })
    }

    /// The canvas size it draws.
    pub(super) fn canvas(&self) -> (u32, u32) {
        self.canvas
    }

    pub(super) fn protect_inputs(&mut self, protected: bool) {
        self.protected_inputs = protected;
    }

    pub(super) fn size(&self) -> (u32, u32) {
        self.size
    }

    pub(super) fn device_lost(&self) -> bool {
        self.gpu.is_lost()
    }

    /// The engine's clock started at `epoch`.
    pub(super) fn set_epoch(&mut self, epoch: Time) {
        self.epoch = epoch;
        self.filters.set_epoch(epoch);
    }

    /// Animated properties evaluated for the last frame [`Compositor::draw`]
    /// drew.
    pub(super) fn animated(&self) -> u32 {
        self.animated
    }

    /// The pictures found since the last call to be another size than the
    /// layout took them to be (by source id), for the scene thread.
    pub(super) fn resized(&mut self) -> std::vec::Drain<'_, (Arc<str>, (u32, u32))> {
        self.resized.drain(..)
    }

    /// Draws in the last frame [`Compositor::draw`] drew.
    pub(super) fn draws(&self) -> u32 {
        self.draws
    }

    /// Draw `scenes` from the next frame on; items they show or hide with
    /// a transition (compared with the scenes before) start it at `at`.
    /// Returns false (keeping the scenes before) if they were compiled for
    /// another canvas size: the scenes for this one are on their way.
    pub(super) fn adopt(&mut self, scenes: Arc<ProgramScenes<P::Frame>>, at: Time) -> bool {
        let compiled = scenes.compiled.clone();
        if compiled.canvas != self.canvas {
            return false;
        }
        if self.cover_until == Time::MAX {
            // The new cover may reuse a scene id and filter position from
            // a live scene, including one just drawn for Studio preview.
            self.forget_pictures();
        }
        self.filters
            .adopt_scenes(&compiled.scenes, Some(scenes.scene_assets.clone()));
        if let Some(old) = &self.inputs {
            let old = old.compiled.clone();
            self.start_item_changes(&old, &compiled, at);
            self.note_exit_deadline(&old, &compiled, at);
        }
        match &mut self.list {
            Some(list) => list.adopt(&self.gpu, &self.renderer, compiled.clone(), at),
            None => {
                self.list = Some(DrawList::new(
                    &self.gpu,
                    &self.renderer,
                    compiled.clone(),
                    at,
                ));
            }
        }
        if self.size != self.canvas
            && let Some(list) = &mut self.list
        {
            list.set_raster_size(self.size);
        }
        // Sources that keep running keep their last frame (and its
        // filters' picture is made again from it).
        let mut frames: Vec<Option<SourceFrame<P::Frame>>> =
            compiled.sources.iter().map(|_| None).collect();
        let exit_sources = self
            .list
            .as_ref()
            .map(DrawList::exit_sources)
            .unwrap_or_default();
        let mut swapped_any = false;
        if let Some(old) = &self.inputs {
            for (index, id) in old.compiled.sources.iter().enumerate() {
                let Some(new) = compiled.source_index(id).map(|new| new as usize) else {
                    if exit_sources.iter().any(|s| s == id) {
                        let filtered = old.filters[index].iter().any(|f| f.enabled);
                        let old_slot = old.slots[index].clone();
                        let swapped = old_slot.as_ref().is_some_and(|os| {
                            scenes
                                .all
                                .iter()
                                .find(|(s, _)| s.as_str() == &**id)
                                .is_some_and(|(_, ns)| !Arc::ptr_eq(os, ns))
                        });
                        let taken = self.frames[index].take();
                        let frame = if swapped { None } else { taken };
                        if swapped && let Some(list) = &mut self.list {
                            list.set_ghost_picture(id.clone(), None);
                        }
                        self.ghost_frames.insert(
                            id.clone(),
                            GhostFrame {
                                frame,
                                hold_only: filtered || swapped,
                                slot: if swapped { None } else { old_slot },
                            },
                        );
                    }
                    continue;
                };
                let same = match (&old.slots[index], &scenes.slots[new]) {
                    (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                    _ => false,
                };
                if same {
                    if let Some(mut frame) = self.frames[index].take() {
                        frame.stale = true;
                        frames[new] = Some(frame);
                    }
                } else {
                    let had_old = old.slots[index].is_some() || self.frames[index].is_some();
                    forget_source_filters(&mut self.filters, &old.compiled, index as u32, id);
                    forget_source_filters(&mut self.filters, &compiled, new as u32, id);
                    swapped_any |= had_old;
                }
            }
        }
        if swapped_any {
            self.freeze_gate.clear();
            self.frozen_move = None;
            if let Some(transitions) = &mut self.transitions {
                transitions.clear_feedback();
            }
        }
        if let Some(list) = &mut self.list {
            for id in &exit_sources {
                if compiled.source_index(id).is_some() {
                    list.set_ghost_picture(id.clone(), None);
                }
            }
        }
        self.ghost_frames.retain(|id, _| {
            compiled.source_index(id).is_none() && exit_sources.iter().any(|s| s == id)
        });
        self.frames = frames;
        self.needed_by_feed[0].clear();
        self.needed_by_feed[1].clear();
        self.told = vec![None; compiled.sources.len()];
        // Mask pictures no source reads any more are let go.
        let masks: Vec<MaskKey> = (scenes.masks.iter().flatten())
            .map(|used| mask_key(&compiled, *used))
            .collect();
        self.filters.retain_masks(|key| masks.contains(key));
        // Keep temporal ring buffers only for running, opted-in sources whose
        // capture slot still matches (resizing depth in place), bounded
        // globally by `TOTAL_RING_BUDGET` and the shared byte budget.
        let mut requested_rings: Vec<(Arc<str>, u32)> = Vec::new();
        let mut slot_unchanged: HashMap<Arc<str>, bool> = HashMap::new();
        for (new_idx, (id, &depth)) in compiled
            .sources
            .iter()
            .zip(&scenes.history_frames)
            .enumerate()
        {
            if depth == 0 || scenes.slots[new_idx].is_none() {
                continue;
            }
            let same_slot = self.inputs.as_ref().is_some_and(|old| {
                old.compiled
                    .source_index(id)
                    .map(|i| i as usize)
                    .is_some_and(
                        |old_idx| match (&old.slots[old_idx], &scenes.slots[new_idx]) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            _ => false,
                        },
                    )
            });
            slot_unchanged.insert(id.clone(), same_slot);
            requested_rings.push((id.clone(), depth));
        }
        self.temporal_rings
            .sync_sources(&requested_rings, &slot_unchanged);
        self.temporal_items.retain(|(_, node_id), (prev_src, _)| {
            compiled.temporal.iter().any(|t| {
                let src = &compiled.sources[t.source as usize];
                t.node_id == *node_id
                    && src == prev_src
                    && slot_unchanged.get(src).copied().unwrap_or(false)
                    && self.temporal_rings.contains_key(src)
            })
        });
        if let Some(list) = &mut self.list {
            for (ti, item) in compiled.temporal.iter().enumerate() {
                let src = &compiled.sources[item.source as usize];
                if !slot_unchanged.get(src).copied().unwrap_or(false) {
                    list.set_temporal_picture(ti as u32, None);
                }
            }
        }
        // Release source filter chains, delays, cached assets, and WGSL shader
        // state for removed or disabled filters.
        self.filters.retain_sources(
            |source_id| {
                compiled
                    .source_index(source_id)
                    .is_some_and(|idx| scenes.filters[idx as usize].iter().any(|f| f.enabled))
            },
            |source_id, fkey| {
                compiled.source_index(source_id).is_some_and(|idx| {
                    scenes.filters[idx as usize].iter().any(|f| {
                        f.enabled && f.key() == fkey && matches!(f.kind, FilterKind::RenderDelay(_))
                    })
                })
            },
        );
        self.filters.retain_assets(
            scenes
                .filters
                .iter()
                .flat_map(|filters| filters.iter())
                .chain(
                    compiled
                        .scenes
                        .iter()
                        .flat_map(|scene| scene.filters.iter()),
                ),
        );
        self.filters.retain_shader_state(
            |source_id| {
                compiled.source_index(source_id).is_some_and(|idx| {
                    scenes.filters[idx as usize]
                        .iter()
                        .any(|f| f.enabled && matches!(f.kind, FilterKind::Shader(_)))
                })
            },
            |file| {
                scenes.filters.iter().any(|filters| {
                    filters.iter().any(|f| {
                        f.enabled && matches!(&f.kind, FilterKind::Shader(s) if s.file == file)
                    })
                }) || compiled.scenes.iter().any(|scene| {
                    scene.filters.iter().any(|f| {
                        f.enabled && matches!(&f.kind, FilterKind::Shader(s) if s.file == file)
                    })
                })
            },
        );
        // Pre-compile configured WGSL filter shaders off the compositor hot
        // path; transition shaders are prewarmed only once `transitions` exists
        // so multiview tiles and scene virtual cameras never compile them.
        for filters in &scenes.filters {
            self.filters.prewarm_shaders(&self.gpu, filters);
        }
        for scene in compiled.scenes.iter() {
            self.filters.prewarm_shaders(&self.gpu, &scene.filters);
        }
        if let Some(transitions) = &self.transitions {
            transitions.retain_shaders(|file| scenes.shader_transitions.iter().any(|f| f == file));
            for file in &scenes.shader_transitions {
                transitions.prewarm_shader(&self.gpu, file);
            }
        }
        self.inputs = Some(scenes);
        true
    }

    /// Start (or stop) the show and hide transitions of items whose
    /// visibility differs between `old` and `new`, at `at`; those under
    /// way follow their items into `new`.
    fn start_item_changes(&mut self, old: &CompiledScenes, new: &CompiledScenes, at: Time) {
        let before: HashMap<NodeId, bool> = old
            .nodes
            .iter()
            .map(|node| (node.id, node.visible))
            .collect();
        let mut after: HashMap<NodeId, (usize, usize)> = HashMap::with_capacity(new.nodes.len());
        for (scene_idx, scene) in new.list.iter().enumerate() {
            for index in scene.nodes.clone() {
                after.insert(new.nodes[index].id, (scene_idx, index));
            }
        }
        self.items.retain(|id, change| match after.get(id) {
            Some(&(scene_idx, index)) => {
                change.scene = scene_idx;
                change.source = new.nodes[index].source;
                true
            }
            None => false,
        });
        for (scene_idx, scene) in new.list.iter().enumerate() {
            for index in scene.nodes.clone() {
                let node = &new.nodes[index];
                let Some(&was) = before.get(&node.id) else {
                    continue;
                };
                if was == node.visible {
                    continue;
                }
                let transition = match node.visible {
                    true => node.show,
                    false => node.hide,
                };
                match transition {
                    Some(transition) => {
                        self.items.insert(
                            node.id,
                            ItemChange {
                                scene: scene_idx,
                                source: node.source,
                                showing: node.visible,
                                began: at,
                                transition,
                            },
                        );
                    }
                    None => {
                        self.items.remove(&node.id);
                    }
                }
            }
        }
    }

    fn note_exit_deadline(&mut self, old: &CompiledScenes, new: &CompiledScenes, at: Time) {
        if !old.nodes.iter().any(|node| node.exit.is_some()) {
            return;
        }
        let mut new_shown = vec![false; new.nodes.len()];
        let mut shown_ids = std::collections::HashSet::with_capacity(new.nodes.len());
        for (ni, node) in new.nodes.iter().enumerate() {
            let shown = node.parent.is_none_or(|p| new_shown[p]) && node.visible;
            new_shown[ni] = shown;
            if shown {
                shown_ids.insert(node.id);
            }
        }
        let mut max_dur: Option<i64> = None;
        for node in &old.nodes {
            if let Some(exit_idx) = node.exit
                && !shown_ids.contains(&node.id)
            {
                let dur = old.item_anims[exit_idx as usize].capped_duration_ns();
                if dur > 0 {
                    max_dur = Some(max_dur.map_or(dur, |prev| prev.max(dur)));
                }
            }
        }
        if let Some(dur) = max_dur {
            let end = Time::from_nanos(at.as_nanos().saturating_add(dur));
            self.exits_until = Some(self.exits_until.map_or(end, |prev| prev.max(end)));
        }
    }

    /// Free all lingering exit ghosts (including those in off-air scenes) once
    /// every exit animation's capped finish time has passed.
    fn prune_expired_exits(&mut self, tick: Time) {
        if let Some(until) = self.exits_until
            && tick >= until
        {
            self.exits_until = None;
            if let Some(list) = &mut self.list {
                list.end_exits();
            }
            self.ghost_frames.clear();
        }
    }

    fn ensure_transitions(&mut self) {
        if self.transitions.is_some() {
            return;
        }
        let transitions = Transitions::new(&self.gpu, self.renderer.format());
        if let Some(inputs) = &self.inputs {
            for file in &inputs.shader_transitions {
                transitions.prewarm_shader(&self.gpu, file);
            }
        }
        self.transitions = Some(transitions);
    }

    /// What a covered program shows: the setup's cover scene, whole and at
    /// once, or black. Items on their way out of it end here: they may show
    /// what an edit just took out of the scene.
    pub(super) fn covered(&mut self) -> OnAir {
        self.items.clear();
        self.exits_until = None;
        self.ghost_frames.clear();
        if let Some(list) = &mut self.list {
            list.end_exits();
        }
        OnAir {
            scene: self
                .inputs
                .as_ref()
                .map_or_else(|| self.black.clone(), |inputs| inputs.cover.clone()),
            from: None,
        }
    }

    /// Also notice a complete On/Off between two draws, and an engine
    /// starting after Off. Never carry a filtered picture across a cut.
    pub(super) fn follow_cover(&mut self, cover: &crate::cover::Cover, tick: Time) -> bool {
        let until = cover.until();
        let covered = tick < until;
        let boundary = if covered { Time::MAX } else { until };
        if boundary != self.cover_until {
            self.cover_until = boundary;
            self.forget_pictures();
        }
        covered
    }

    /// Hold the whole cover, including for a scene sent directly to a
    /// camera. Check the same inputs (including masks) and presentation
    /// window as the draw, so there is no intervening empty screen layer.
    fn waiting_for_screen(&self, limit: Time) -> bool {
        self.cover_until != Time::MAX
            && self.cover_until.as_nanos() != i64::MIN
            && self.inputs.as_ref().is_some_and(|inputs| {
                self.needed.iter().any(|&index| {
                    let index = index as usize;
                    // After a fresh draw, a busy producer must never flash
                    // the cover back on. The renderer has its own copy.
                    self.frames[index]
                        .as_ref()
                        .is_none_or(|f| f.at < self.cover_until)
                        && match &inputs.slots[index] {
                            Some(slot) => slot.waiting_for_screen(self.cover_until, limit),
                            None => inputs.configured_screens[index],
                        }
                })
            })
    }

    fn forget_pictures(&mut self) {
        self.clear_inputs(false, None);
        for shown in &mut self.shown {
            shown.frame = None;
            shown.picture = None;
            shown.rgb = false;
            shown.ycbcr = false;
            shown.ten_bit = false;
            shown.seen.clear();
            shown.temporal_seen.clear();
        }
        self.needed_by_feed[0].clear();
        self.needed_by_feed[1].clear();
        self.filters.forget_pictures();
        self.temporal_rings.clear();
        self.temporal_items.clear();
        self.ghost_frames.clear();
        self.exits_until = None;
        self.items.clear();
        if let Some(list) = &mut self.list {
            list.end_exits();
            for index in 0..list.compiled().temporal.len() {
                list.set_temporal_picture(index as u32, None);
            }
        }
        if let Some(transitions) = &mut self.transitions {
            transitions.clear_feedback();
        }
        self.overlays = [None, None];
        self.scratch = None;
        self.move_tracker.clear();
        self.freeze_gate.clear();
        self.frozen_move = None;
    }

    /// The scene `id` (the first scene if `None`), as an index.
    fn scene(&self, id: Option<&str>) -> Option<usize> {
        self.list.as_ref()?.compiled().scene_index(id)
    }

    /// What the items zoomed to the mouse show in the frame of `on_air` just
    /// drawn.
    pub(super) fn zoomed(&self, on_air: Option<&OnAir>) -> Vec<ZoomedItem> {
        let scene = self.scene(on_air.map(|on_air| &*on_air.scene));
        match (&self.list, scene) {
            (Some(list), Some(scene)) => list.zoomed_items(scene),
            _ => Vec::new(),
        }
    }

    /// Forget what `feed` drew last (it isn't wanted any more), so its
    /// frame goes back to the pool. The preview's scene, drawn again, comes
    /// on air again.
    pub(super) fn forget(&mut self, feed: Feed) {
        let idx = feed as usize;
        self.shown[idx].frame = None;
        self.shown[idx].picture = None;
        self.shown[idx].rgb = false;
        self.shown[idx].ycbcr = false;
        self.shown[idx].ten_bit = false;
        self.shown[idx].seen.clear();
        self.shown[idx].temporal_seen.clear();
        self.needed_by_feed[idx].clear();
        self.evict_inputs[idx] = false;
        if feed == Feed::Program && self.to_ycbcr.is_some() {
            self.pool = None;
            self.pool_10 = None;
            self.targets.clear();
        }
        if feed == Feed::Preview {
            self.starts[Feed::Preview as usize].clear();
            self.temporal_items.retain(|(f, _), _| *f != Feed::Preview);
        }
        if self.shown.iter().all(|shown| shown.frame.is_none()) {
            self.clear_inputs(false, None);
            self.overlays = [None, None];
            self.scratch = None;
            self.pictures.clear();
            self.targets.clear();
            if self.picture != self.private_picture {
                self.picture = self.private_picture.clone();
                self.picture_view = self.picture.create_view(&Default::default());
                self.picture_bound = bind(&self.gpu, self.to_ycbcr.as_ref(), &self.picture);
            }
        }
    }

    /// Release the Y'CbCr pool, cached plane views, and any cached Y'CbCr
    /// program frame when no Y'CbCr consumer remains, keeping a cached RGB
    /// frame so a still preview stays at zero redraws.
    pub(super) fn forget_ycbcr(&mut self) {
        if self.to_ycbcr.is_none() {
            return;
        }
        self.pool = None;
        self.pool_10 = None;
        self.targets.clear();
        let shown = &mut self.shown[Feed::Program as usize];
        if shown.ycbcr {
            shown.ycbcr = false;
            shown.ten_bit = false;
            if shown.rgb {
                shown.frame = shown
                    .frame
                    .take()
                    .map(|frame| frame.map(|(_, rgb)| (None, rgb)));
            } else {
                shown.frame = None;
                shown.picture = None;
            }
        }
    }

    /// Bindings may not sample an evicted native buffer after it is recycled.
    /// Earlier submissions have their own input holds through completion.
    fn clear_inputs(&mut self, auxiliary_only: bool, keep_feed: Option<Feed>) {
        let mut affected = [false; 2];
        if let Some(list) = &mut self.list {
            for (source, frame) in self.frames.iter_mut().enumerate() {
                let src = source as u32;
                if auxiliary_only
                    && (frame.as_ref().is_none_or(|frame| !frame.auxiliary)
                        || keep_feed
                            .is_some_and(|keep| self.needed_by_feed[keep as usize].contains(&src)))
                {
                    continue;
                }
                list.set_picture(src, None);
                if frame.take().is_some() {
                    for (f, flag) in affected.iter_mut().enumerate() {
                        if self.shown[f].seen.iter().any(|(s, _)| *s == src)
                            || self.needed_by_feed[f].contains(&src)
                        {
                            *flag = true;
                        }
                    }
                }
            }
            if !auxiliary_only || keep_feed.is_none() {
                for (id, ghost) in &mut self.ghost_frames {
                    if auxiliary_only && ghost.frame.as_ref().is_none_or(|frame| !frame.auxiliary) {
                        continue;
                    }
                    if ghost.frame.take().is_some() {
                        list.set_ghost_picture(id.clone(), None);
                        affected = [true, true];
                    }
                }
            }
        }
        // Re-importing even an unchanged picture may submit filter/mask work.
        // Do not take the unfenced reuse shortcut on affected feeds.
        for (f, flag) in affected.into_iter().enumerate() {
            if flag {
                self.shown[f].seen.clear();
                self.shown[f].temporal_seen.clear();
            }
        }
        if !auxiliary_only {
            self.evict_inputs = [false; 2];
        }
    }

    fn fence_inputs(&mut self, inputs: Vec<P::Frame>) {
        if !inputs.is_empty() && !self.gpu.is_lost() {
            let encoder = self.gpu.device.create_command_encoder(&Default::default());
            let done = self.in_flight.submit(&self.gpu, encoder.finish());
            done.then(move |_| drop(inputs));
        }
    }

    /// Note that `feed` shows `scenes` (by id) at `tick`: those it didn't
    /// show before start showing now.
    fn note_starts(&mut self, feed: Feed, scenes: [Option<&Arc<str>>; 2], tick: Time) {
        let starts = &mut self.starts[feed as usize];
        let showing = |id: &Arc<str>| scenes.iter().flatten().any(|scene| scene[..] == id[..]);
        if starts.len() == scenes.iter().flatten().count()
            && starts.iter().all(|(id, _)| showing(id))
        {
            return;
        }
        starts.retain(|(id, _)| showing(id));
        for scene in scenes.into_iter().flatten() {
            if !starts.iter().any(|(id, _)| **id == **scene) {
                starts.push((scene.clone(), tick));
            }
        }
    }

    /// Evaluate the animations of scene `scene` (an index) and of the
    /// scenes it shows at `at`, for `feed`. Returns whether a record
    /// changed.
    fn animate(&mut self, feed: Feed, scene: usize, at: Time) -> bool {
        let on_air = self.start(feed, scene, at);
        let epoch = self.epoch;
        self.list.as_mut().is_some_and(|list| {
            list.zoom(scene, self.zoomed_at, &self.zooming);
            list.animate(scene, at, on_air, epoch)
        })
    }

    /// Note which sources are zoomed to the mouse at `at`, in any scene:
    /// one atomic load for each screen when none is.
    fn gather_zooms(&mut self, at: Time) {
        self.zoomed_at = at;
        self.zooming.clear();
        let Some(inputs) = &self.inputs else {
            return;
        };
        for (index, slot) in inputs.slots.iter().enumerate() {
            if let Some(zoom) = slot.as_ref().and_then(|slot| slot.zoom.get())
                && zoom.live(at)
            {
                let filters = &inputs.filters[index];
                let map = |size| crate::filter::placed_by(filters, size);
                self.zooming.push(zoom.frame(index as u32, at, map));
            }
        }
    }

    /// When `feed` started showing scene `scene` (an index); `at` if it
    /// didn't note it.
    fn start(&self, feed: Feed, scene: usize, at: Time) -> Time {
        let Some(list) = &self.list else {
            return at;
        };
        let id = &list.compiled().list[scene].id;
        self.starts[feed as usize]
            .iter()
            .find(|(scene, _)| scene == id)
            .map_or(at, |(_, start)| *start)
    }

    /// The canvas showing what is on air (the first scene if nothing is)
    /// at `tick`, drawn from each source's newest frame captured no later
    /// than `limit`, for `feed`, and whether it is the frame drawn last
    /// time sent again because nothing changed. `None` if every canvas
    /// frame is still in use downstream (the frame is then dropped).
    pub(super) fn draw(
        &mut self,
        feed: Feed,
        on_air: Option<&OnAir>,
        tick: Time,
        limit: Time,
        rgb: bool,
    ) -> Result<Option<Drawn<P::Frame>>> {
        let outputs = DrawOutputs {
            rgb,
            ycbcr: feed == Feed::Program,
            ten_bit: false,
        };
        let Some((frame, reused)) = self.draw_with(feed, on_air, tick, limit, outputs)? else {
            return Ok(None);
        };
        let frame = frame.map(|(canvas, rgb)| {
            let primary = canvas
                .or_else(|| rgb.clone())
                .expect("draw produces the requested primary frame");
            (primary, rgb)
        });
        Ok(Some((frame, reused)))
    }

    /// Like [`Compositor::draw`] for [`Feed::Program`], letting callers skip
    /// the Y'CbCr conversion and pool when only RGB monitors are watching or
    /// request 10-bit Y'CbCr (`x420` / P010) when supported.
    pub(super) fn draw_program(
        &mut self,
        on_air: Option<&OnAir>,
        tick: Time,
        limit: Time,
        outputs: DrawOutputs,
    ) -> Result<Option<ProgramDrawn<P::Frame>>> {
        self.draw_with(Feed::Program, on_air, tick, limit, outputs)
    }

    fn draw_with(
        &mut self,
        feed: Feed,
        on_air: Option<&OnAir>,
        tick: Time,
        limit: Time,
        outputs: DrawOutputs,
    ) -> Result<Option<ProgramDrawn<P::Frame>>> {
        if !self.in_flight.available()? {
            return Ok(None);
        }
        if self.evict_inputs[feed as usize] {
            self.evict_inputs[feed as usize] = false;
            let keep = (feed == Feed::Preview).then_some(Feed::Program);
            self.clear_inputs(true, keep);
            // Yield this draw's admission turn to owners waiting without a
            // cache. Immediate reacquisition can let the same first sixteen
            // scenes monopolize capacity forever at a common frame rate.
            if !self.protected_inputs {
                return Ok(None);
            }
        }
        self.input_refused = false;
        self.prune_expired_exits(tick);
        let mut changing = on_air.and_then(|on_air| on_air.from.as_ref());
        let mut scene = self.scene(on_air.map(|on_air| &*on_air.scene));
        let mut from = changing.and_then(|changing| self.scene(Some(&changing.scene)));
        if feed == Feed::Preview {
            self.note_starts(feed, [on_air.map(|on_air| &on_air.scene), None], tick);
        }
        self.gather(scene, from);
        // Keep the returning sources active while drawing the cover.
        // The recording clock and the camera keep their normal cadence.
        if self.waiting_for_screen(limit) {
            let cover = self.covered();
            scene = self.scene(Some(&cover.scene));
            from = None;
            changing = None;
            self.gather(scene, from);
        }
        self.needed_by_feed[feed as usize].clone_from(&self.needed);
        // Hidden auxiliary inputs have no replacement attempts of their own;
        // retaining them here could starve another, still-visible scene. Keep
        // inputs still needed by the other Studio Mode feed.
        let mut affected = [false; 2];
        if let Some(list) = &mut self.list {
            for (source, frame) in self.frames.iter_mut().enumerate() {
                let src = source as u32;
                if frame.as_ref().is_some_and(|frame| frame.auxiliary)
                    && !self.needed_by_feed[0].contains(&src)
                    && !self.needed_by_feed[1].contains(&src)
                {
                    list.set_picture(src, None);
                    *frame = None;
                    for (f, flag) in affected.iter_mut().enumerate() {
                        if self.shown[f].seen.iter().any(|(s, _)| *s == src) {
                            *flag = true;
                        }
                    }
                }
            }
        }
        for (f, flag) in affected.into_iter().enumerate() {
            if flag {
                self.shown[f].seen.clear();
                self.shown[f].temporal_seen.clear();
            }
        }
        self.gather_zooms(limit);
        let moving = self.update_frames(feed, scene, from, tick, limit)?
            || scene.is_some_and(|index| {
                self.list
                    .as_ref()
                    .is_some_and(|list| list.compiled().list[index].moving_filters)
            });
        let animating = self.update_looks(limit);
        if changing.is_none() {
            if feed == Feed::Program {
                self.move_tracker.clear();
                self.freeze_gate.clear();
                self.frozen_move = None;
                if let Some(transitions) = &mut self.transitions {
                    transitions.clear_feedback();
                }
                if self.stinger.is_none() {
                    self.overlays = [None, None];
                }
            }
            if let Some(scene) = scene {
                self.animate(feed, scene, tick);
            }
        }
        let (version, generation) = match (&self.inputs, &self.list) {
            (Some(inputs), Some(list)) => (inputs.version, list.generation()),
            _ => (0, 0),
        };
        // Without a conversion the program's frame is the BGRA canvas
        // itself, also handed to monitors: one frame drawn, not two.
        let direct = feed == Feed::Program && self.to_ycbcr.is_none();
        let want_ycbcr = feed == Feed::Program && !direct && outputs.ycbcr;
        let want_encoder = feed == Feed::Program && (direct || outputs.ycbcr);
        // Resolve 10-bit availability before the reuse check so a fallback to
        // 8-bit still reuses unchanged frames instead of redrawing every tick.
        let use_ten_bit = want_ycbcr && outputs.ten_bit && self.ensure_ten_bit_pool();
        let wanted = DrawOutputs {
            rgb: outputs.rgb,
            ycbcr: want_encoder,
            ten_bit: use_ten_bit,
        };
        let shown = &self.shown[feed as usize];
        let have = DrawOutputs {
            rgb: shown.rgb,
            ycbcr: shown.ycbcr,
            ten_bit: shown.ten_bit,
        };
        if let Some(frame) = &shown.frame
            && changing.is_none()
            && !shown.changing
            && self.stinger.is_none()
            && !moving
            && !animating
            && !self.input_refused
            && shown.version == version
            && shown.generation == generation
            && shown.scene == scene
            && shown.seen == self.seen
            && shown.temporal_seen == self.temporal_seen
            && outputs_reusable(have, wanted)
        {
            let reused = frame.clone();
            if let Some(list) = &mut self.list {
                list.take_animated();
            }
            return Ok(Some((reused, true)));
        }
        // Cached imports do not retain their CVPixelBuffers. Collect before any
        // fallible pool/target/transition step so every `None` or `Err` exit
        // fences work already submitted by `update_frames` or `draw_transition`.
        let inputs: Vec<_> = self
            .frames
            .iter()
            .flatten()
            .chain(self.ghost_frames.values().filter_map(|g| g.frame.as_ref()))
            .map(|frame| frame._frame.clone())
            .collect();
        let monitor = outputs.rgb;
        let prepared = (|| -> Result<Option<Prepared<P::Frame>>> {
            // Keep showing the last completed picture while input capacity is
            // reclaimed; never publish a black/partial replacement on refusal.
            if self.input_refused {
                return Ok(None);
            }
            let rgb = if monitor && !direct {
                self.rgb_pool.take()?
            } else {
                None
            };
            let canvas = if want_encoder {
                let Some(frame) = self.take_encoder_frame(direct, use_ten_bit)? else {
                    return Ok(None);
                };
                Some(frame)
            } else {
                None
            };
            let rgb = if direct && monitor {
                canvas.clone()
            } else {
                rgb
            };
            // On `Feed::Program` with an encoder output, an empty `rgb_pool`
            // falls back to `private_picture` below instead of dropping the
            // encoder's frame. Without one (preview or RGB-only idle program),
            // `rgb` itself is the only output.
            if !want_encoder && rgb.is_none() {
                return Ok(None);
            }
            if let Some(list) = &mut self.list {
                list.next_tick();
                list.take_draws();
            }
            match (direct, &canvas, &rgb) {
                (true, Some(canvas), _) => self.picture_target(canvas)?,
                (false, _, Some(rgb)) => self.picture_target(rgb)?,
                _ => {
                    if self.picture != self.private_picture {
                        self.picture = self.private_picture.clone();
                        self.picture_view = self.picture.create_view(&Default::default());
                        self.picture_bound = bind(&self.gpu, self.to_ycbcr.as_ref(), &self.picture);
                    }
                    if !monitor && self.shown[Feed::Preview as usize].frame.is_none() {
                        self.pictures.clear();
                    }
                }
            }
            let ycbcr = match (want_ycbcr, &canvas) {
                (true, Some(canvas)) => Some(self.target_views(canvas)?),
                _ => None,
            };
            let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
            match changing {
                None => {
                    let view = self.picture_view.clone();
                    self.encode_scene(&mut encoder, scene, &view, tick);
                }
                Some(changing) => {
                    self.draw_transition(feed, changing, scene, from, tick, limit)?;
                }
            }
            if let (Some((luma, chroma)), Some(to_ycbcr), Some(bound)) =
                (ycbcr, &self.to_ycbcr, &self.picture_bound)
            {
                if use_ten_bit {
                    to_ycbcr.encode_10bit(&self.gpu, &mut encoder, bound, &luma, &chroma);
                } else {
                    to_ycbcr.encode(&mut encoder, bound, &luma, &chroma);
                }
            }
            Ok(Some((canvas, rgb, encoder)))
        })();
        let (canvas, rgb, encoder) = match prepared {
            Ok(Some(ready)) => ready,
            Ok(None) => {
                self.fence_inputs(inputs);
                return Ok(None);
            }
            Err(err) => {
                self.fence_inputs(inputs);
                return Err(err);
            }
        };
        let done = self.in_flight.submit(&self.gpu, encoder.finish());
        done.then(move |_| drop(inputs));
        self.draws = self.list.as_mut().map_or(0, DrawList::take_draws);
        self.animated = self.list.as_mut().map_or(0, DrawList::take_animated);
        let has_rgb = rgb.is_some();
        let has_ycbcr = canvas.is_some();
        let canvas = PendingFrame::new((canvas, rgb), done);
        let shown = &mut self.shown[feed as usize];
        shown.frame = Some(canvas.clone());
        shown.picture = Some(self.picture.clone());
        shown.changing = changing.is_some();
        shown.rgb = has_rgb;
        shown.ycbcr = has_ycbcr;
        shown.ten_bit = has_ycbcr && use_ten_bit;
        shown.version = version;
        shown.generation = generation;
        shown.scene = scene;
        std::mem::swap(&mut shown.seen, &mut self.seen);
        std::mem::swap(&mut shown.temporal_seen, &mut self.temporal_seen);
        Ok(Some((canvas, false)))
    }

    fn ensure_ten_bit_pool(&mut self) -> bool {
        if self.pool_10.is_some() {
            return true;
        }
        if self.ten_bit_unavailable || !self.gpu.supports_ycbcr_10bit() {
            self.ten_bit_unavailable = true;
            return false;
        }
        match self
            .platform
            .ycbcr_frame_pool_10bit(self.size.0, self.size.1)
        {
            Ok(Some(pool)) => {
                self.pool_10 = Some(pool);
                true
            }
            Ok(None) => {
                self.ten_bit_unavailable = true;
                false
            }
            Err(err) => {
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "10-bit Y'CbCr pool unavailable ({}×{}), falling back to 8-bit: {err:#}",
                    self.size.0,
                    self.size.1
                );
                self.ten_bit_unavailable = true;
                false
            }
        }
    }

    fn take_encoder_frame(&mut self, direct: bool, ten_bit: bool) -> Result<Option<P::Frame>> {
        if ten_bit {
            if self.pool.take().is_some() {
                self.targets
                    .retain(|target| target.0.format() == wgpu::TextureFormat::R16Unorm);
            }
            return self
                .pool_10
                .as_mut()
                .expect("10-bit pool ensured before draw")
                .take();
        }
        if self.pool_10.take().is_some() {
            self.targets
                .retain(|target| target.0.format() != wgpu::TextureFormat::R16Unorm);
        }
        if self.pool.is_none() {
            let pool = if direct {
                self.platform.frame_pool(self.size.0, self.size.1)?
            } else {
                self.platform.ycbcr_frame_pool(self.size.0, self.size.1)?
            };
            self.pool = Some(pool);
        }
        self.pool.as_mut().expect("initialized above").take()
    }

    /// Finish handing off submitted frames before replacing this compositor.
    pub(super) fn drain(&mut self) -> Result<()> {
        self.in_flight.drain()
    }

    fn picture_target(&mut self, frame: &P::Frame) -> Result<()> {
        let texture = match self.importer.target_cached(frame)? {
            Some(texture) => texture,
            None => {
                self.picture = self.importer.target(frame)?;
                self.picture_view = self.picture.create_view(&Default::default());
                self.picture_bound = bind(&self.gpu, self.to_ycbcr.as_ref(), &self.picture);
                return Ok(());
            }
        };
        self.count += 1;
        let count = self.count;
        self.pictures.retain(|picture| count - picture.3 < 600);
        let index = match self
            .pictures
            .iter()
            .position(|picture| picture.0 == texture)
        {
            Some(index) => index,
            None => {
                let view = texture.create_view(&Default::default());
                let bound = bind(&self.gpu, self.to_ycbcr.as_ref(), &texture);
                self.pictures.push((texture, view, bound, count));
                self.pictures.len() - 1
            }
        };
        let picture = &mut self.pictures[index];
        picture.3 = count;
        self.picture = picture.0.clone();
        self.picture_view = picture.1.clone();
        self.picture_bound = picture.2.clone();
        Ok(())
    }

    /// The sources a frame of `scene` (changing from `from`) shows, into
    /// `needed`: the scenes', and those of items still hiding.
    fn gather(&mut self, scene: Option<usize>, from: Option<usize>) {
        self.needed.clear();
        let Some(list) = &self.list else {
            return;
        };
        let compiled = list.compiled();
        let masks = self
            .inputs
            .as_ref()
            .map_or(&[][..], |inputs| &inputs.masks[..]);
        for scene in [scene, from].into_iter().flatten() {
            for &source in &compiled.list[scene].sources {
                need(&mut self.needed, masks, compiled, source, 0);
            }
        }
        // Items hiding with a transition in a drawn scene still show their sources.
        if !self.items.is_empty() {
            let is_active = |sc: usize| {
                [scene, from]
                    .into_iter()
                    .flatten()
                    .any(|root| root == sc || compiled.list[root].nested.contains(&(sc as u32)))
            };
            for change in self.items.values().filter(|change| !change.showing) {
                if is_active(change.scene)
                    && let Some(source) = change.source
                {
                    need(&mut self.needed, masks, compiled, source, 0);
                }
            }
        }
        // Items playing an `exit` animation still need their sources if present.
        for id in list.exit_sources() {
            if let Some(source) = compiled.source_index(&id) {
                need(&mut self.needed, masks, compiled, source, 0);
            }
        }
    }

    /// Take the newest frame of each source in `needed` captured no later
    /// than `limit` (a source's last frame if none is new), through its
    /// filters, and show it in the draw list; note the frames' times in
    /// `seen`. Filters, and scenes drawn as masks, are drawn for `tick`,
    /// the frame's presentation time (`limit` only picks frames). Returns
    /// whether a source's filters move by themselves.
    fn update_frames(
        &mut self,
        feed: Feed,
        scene: Option<usize>,
        from: Option<usize>,
        tick: Time,
        limit: Time,
    ) -> Result<bool> {
        self.seen.clear();
        self.temporal_seen.clear();
        let (Some(inputs), Some(list)) = (self.inputs.clone(), self.list.as_mut()) else {
            return Ok(false);
        };
        let compiled = list.compiled().clone();
        self.active_scenes.clear();
        if !compiled.temporal.is_empty() {
            for sc in [scene, from].into_iter().flatten() {
                if !self.active_scenes.contains(&sc) {
                    self.active_scenes.push(sc);
                }
                for &nested in &compiled.list[sc].nested {
                    let nested = nested as usize;
                    if !self.active_scenes.contains(&nested) {
                        self.active_scenes.push(nested);
                    }
                }
            }
        }
        let mut moving = false;
        self.remade.clear();
        self.remade.resize(compiled.sources.len(), false);
        self.mask_scenes.clear();
        for &source in &self.needed {
            let index = source as usize;
            let newest = inputs.slots[index]
                .as_ref()
                .and_then(|slot| slot.viewer_frame(Some(limit), self.cover_until));
            let filters = &inputs.filters[index];
            let id = &*compiled.sources[index];
            // Its masks' pictures: their sources came before it in
            // `needed`; scenes are drawn now, from those sources.
            let mut masks_changed = false;
            for &used in &inputs.masks[index] {
                match used {
                    MaskUse::Source(mask) => masks_changed |= self.remade[mask as usize],
                    MaskUse::Scene(scene) => {
                        masks_changed = true;
                        if self.mask_scenes.contains(&scene) {
                            continue;
                        }
                        self.mask_scenes.push(scene);
                        let scene = scene as usize;
                        list.zoom(scene, self.zoomed_at, &self.zooming);
                        list.animate(scene, tick, self.epoch, self.epoch);
                        let mut encoder =
                            self.gpu.device.create_command_encoder(&Default::default());
                        list.upload(&mut encoder);
                        let canvas = list.encode_canvas(
                            &self.gpu,
                            &self.renderer,
                            &mut encoder,
                            scene,
                            &mut self.filters,
                            tick,
                        );
                        self.gpu.queue.submit([encoder.finish()]);
                        if let Some(canvas) = canvas {
                            let key = MaskKey::Scene(compiled.list[scene].id.to_string());
                            let most = largest(&self.frames, &inputs.masks, used);
                            let own = Some(compiled.canvas);
                            self.filters.set_mask(
                                &self.gpu,
                                &self.renderer,
                                key,
                                &canvas,
                                own,
                                most,
                            );
                        }
                    }
                }
            }
            match newest {
                None if inputs.slots[index].as_ref().is_some_and(|slot| {
                    slot.screen_edge.get().is_some() || slot.inactive_screen()
                }) =>
                {
                    let had_frame = self.frames[index].take().is_some();
                    let had_mask = forget_source_filters(&mut self.filters, &compiled, source, id);
                    if had_frame || had_mask {
                        self.remade[index] = true;
                    }
                    let source_id = &compiled.sources[index];
                    self.temporal_rings.clear_source(source_id);
                    self.temporal_items.retain(|_, (src, _)| src != source_id);
                    for (ti, item) in compiled.temporal.iter().enumerate() {
                        if item.source == source {
                            list.set_temporal_picture(ti as u32, None);
                        }
                    }
                    self.freeze_gate.clear();
                    self.frozen_move = None;
                    if let Some(transitions) = &mut self.transitions {
                        transitions.clear_feedback();
                    }
                }
                Some((frame, at)) if self.frames[index].as_ref().is_none_or(|f| f.at != at) => {
                    // Masks use the same source-frame cache, so they carry
                    // this permit through the GPU completion fence too.
                    let usage = if self.protected_inputs {
                        crate::FrameUse::Composition
                    } else {
                        crate::FrameUse::Auxiliary
                    };
                    let Some(frame) = P::retain_frame(&frame, usage) else {
                        self.input_refused = true;
                        if !self.protected_inputs
                            && self.frames[index]
                                .as_ref()
                                .is_some_and(|frame| frame.auxiliary)
                        {
                            self.evict_inputs[feed as usize] = true;
                        }
                        continue;
                    };
                    let imported = match self.importer.import_cached(&frame) {
                        Ok(Some(imported)) => Ok((imported, true)),
                        Ok(None) => self.importer.import(&frame).map(|i| (i, false)),
                        Err(err) => Err(err),
                    };
                    let (imported, cached) = match imported {
                        Ok(pair) => pair,
                        Err(err) => {
                            if self.gpu.is_lost() {
                                return Err(err);
                            }
                            let reason = format!("{err:#}");
                            isocast_diagnostics::diagnostic!(
                                "error";
                                "isocastd: source {id:?} failed GPU import: {reason}"
                            );
                            if let Some(slot) = &inputs.slots[index] {
                                slot.stop(reason);
                            }
                            let had_frame = self.frames[index].take().is_some();
                            let had_mask =
                                forget_source_filters(&mut self.filters, &compiled, source, id);
                            if had_frame || had_mask {
                                self.remade[index] = true;
                            }
                            let source_id = &compiled.sources[index];
                            self.temporal_rings.clear_source(source_id);
                            self.temporal_items.retain(|_, (src, _)| src != source_id);
                            for (ti, item) in compiled.temporal.iter().enumerate() {
                                if item.source == source {
                                    list.set_temporal_picture(ti as u32, None);
                                }
                            }
                            list.set_picture(source, None);
                            continue;
                        }
                    };
                    let picture = filtered(
                        &mut self.filters,
                        &self.gpu,
                        &self.renderer,
                        id,
                        &imported,
                        filters,
                        tick,
                    );
                    let group = group(list, &self.gpu, &self.renderer, &imported, &picture, cached);
                    self.remade[index] = true;
                    self.frames[index] = Some(SourceFrame {
                        _frame: frame,
                        auxiliary: usage == crate::FrameUse::Auxiliary,
                        at,
                        imported,
                        picture,
                        group,
                        cached,
                        stale: false,
                        filtered_at: tick,
                    });
                }
                // The same frame: upgrade an auxiliary lease when protected,
                // and re-filter only for new filters, changed masks, or moving
                // filters not yet evaluated at this `tick` (avoids double-
                // stepping shaders across Studio Mode feeds).
                _ => {
                    if let Some(current) = &mut self.frames[index] {
                        if self.protected_inputs
                            && current.auxiliary
                            && let Some(retained) =
                                P::retain_frame(&current._frame, crate::FrameUse::Composition)
                        {
                            current._frame = retained;
                            current.auxiliary = false;
                        }
                        if masks_changed
                            || current.stale
                            || (inputs.moving[index] && current.filtered_at != tick)
                        {
                            current.stale = false;
                            current.filtered_at = tick;
                            self.remade[index] = true;
                            current.picture = filtered(
                                &mut self.filters,
                                &self.gpu,
                                &self.renderer,
                                id,
                                &current.imported,
                                filters,
                                tick,
                            );
                            current.group = group(
                                list,
                                &self.gpu,
                                &self.renderer,
                                &current.imported,
                                &current.picture,
                                current.cached,
                            );
                        }
                    }
                }
            }
            moving |= inputs.moving[index] || masks_changed;
            let current = self.frames[index].as_ref();
            // Its picture masks others (#115): theirs are drawn after it.
            if inputs.masking[index]
                && self.remade[index]
                && let Some(frame) = current
            {
                let key = MaskKey::Source(id.to_string());
                let most = largest(&self.frames, &inputs.masks, MaskUse::Source(source));
                self.filters
                    .set_mask(&self.gpu, &self.renderer, key, &frame.picture, None, most);
            }
            list.set_picture(
                source,
                current.map(|frame| (&frame.picture, frame.group.clone())),
            );
            if inputs.history_frames[index] > 0
                && let Some(frame) = current
                && (!self.is_tile
                    || compiled.temporal.iter().any(|t| {
                        t.source == source && self.active_scenes.contains(&(t.scene as usize))
                    }))
            {
                if self.remade[index] {
                    self.temporal_rings.push_remade_frame(
                        &compiled.sources[index],
                        &self.gpu,
                        &self.renderer,
                        &frame.picture,
                        frame.at,
                    );
                } else {
                    self.temporal_rings.push_frame(
                        &compiled.sources[index],
                        &self.gpu,
                        &self.renderer,
                        &frame.picture,
                        frame.at,
                    );
                }
            }
            if let Some(frame) = current {
                self.seen.push((source, frame.at));
                // Layout took the picture to be another size: tell the
                // scene thread (once per size).
                let size = (frame.picture.width, frame.picture.height);
                if let LaidOut::Read(laid_out) = compiled.sized[index]
                    && laid_out != Some(size)
                    && self.told[index] != Some(size)
                {
                    self.told[index] = Some(size);
                    self.resized.push((compiled.sources[index].clone(), size));
                }
            }
        }
        // Sample only per-item temporal draws belonging to scenes currently on
        // air (or transitioning from, including nested scenes). Inactive scenes'
        // temporal cursors/frozen snapshots are cleared so switching to a scene
        // anchors `freeze` / `speed` at switch time instead of startup.
        if !compiled.temporal.is_empty() {
            for (ti, item) in compiled.temporal.iter().enumerate() {
                let key = (feed, item.node_id);
                let item_scene = item.scene as usize;
                if !self.active_scenes.contains(&item_scene)
                    || !node_is_shown(&compiled, item_scene, item.node_id, &self.items)
                {
                    self.temporal_items.remove(&key);
                    list.set_temporal_picture(ti as u32, None);
                    continue;
                }
                let source_id = &compiled.sources[item.source as usize];
                let sampled = self
                    .temporal_rings
                    .get(source_id)
                    .filter(|gpu_ring| !gpu_ring.ring().is_empty())
                    .and_then(|gpu_ring| {
                        let (prev_src, state) =
                            self.temporal_items.entry(key).or_insert_with(|| {
                                (
                                    source_id.clone(),
                                    TemporalItemState::new(tick, item.settings),
                                )
                            });
                        if prev_src != source_id {
                            *prev_src = source_id.clone();
                            *state = TemporalItemState::new(tick, item.settings);
                        }
                        state.try_sample(gpu_ring.ring(), item.settings, tick, |slot| {
                            match slot.deep_copy(&self.gpu, &self.renderer) {
                                Ok(copy) => Some(copy),
                                Err(err) => {
                                    isocast_diagnostics::diagnostic!(
                                        "warn";
                                        "isocastd: temporal freeze copy skipped for source {source_id:?}: {err}"
                                    );
                                    None
                                }
                            }
                        })
                    });
                self.temporal_seen
                    .push((ti as u32, sampled.map(|(at, _)| at)));
                if sampled.is_some() && self.remade[item.source as usize] {
                    moving = true;
                }
                list.set_temporal_picture(
                    ti as u32,
                    sampled.map(|(_, slot)| (&slot.frame, slot.group.clone())),
                );
            }
        } else if !self.temporal_items.is_empty() {
            self.temporal_items.retain(|(f, _), _| *f != feed);
        }
        // Keep sources of removed exiting items updated from `inputs.all` when
        // unfiltered; filtered exiting sources hold their last filtered frame
        // so masks, crops, keys, and shaders are never stripped mid-exit.
        let exit_sources = list.exit_sources();
        self.ghost_frames.retain(|id, _| {
            compiled.source_index(id).is_none() && exit_sources.iter().any(|s| s == id)
        });
        for id in exit_sources {
            if compiled.source_index(&id).is_some() {
                list.set_ghost_picture(id, None);
                continue;
            }
            let slot_in_all = inputs
                .all
                .iter()
                .find(|(slot_id, _)| slot_id.as_str() == &*id)
                .map(|(_, slot)| slot);
            let newest =
                slot_in_all.and_then(|slot| slot.viewer_frame(Some(limit), self.cover_until));
            let (hold_only, slot_swapped, old_screen_cleared) = match self.ghost_frames.get(&id) {
                Some(ghost) => {
                    let swapped = match (&ghost.slot, slot_in_all) {
                        (Some(old_slot), Some(new_slot)) => !Arc::ptr_eq(old_slot, new_slot),
                        _ => false,
                    };
                    let old_cleared = slot_in_all.is_none()
                        && ghost.slot.as_ref().is_some_and(|slot| {
                            slot.viewer_frame(Some(limit), self.cover_until).is_none()
                                && (slot.screen_edge.get().is_some() || slot.inactive_screen())
                        });
                    (ghost.hold_only, swapped, old_cleared)
                }
                None => (false, false, false),
            };
            let screen_cleared = old_screen_cleared
                || (newest.is_none()
                    && slot_in_all.is_some_and(|slot| {
                        slot.screen_edge.get().is_some() || slot.inactive_screen()
                    }));
            if slot_swapped || screen_cleared {
                if let Some(ghost) = self.ghost_frames.get_mut(&id) {
                    if ghost.frame.take().is_some() {
                        moving = true;
                    }
                    ghost.hold_only = true;
                    if slot_swapped {
                        ghost.slot = None;
                    }
                }
                list.set_ghost_picture(id, None);
                continue;
            }
            if !hold_only
                && let Some((frame, at)) = newest
                && self
                    .ghost_frames
                    .get(&id)
                    .and_then(|ghost| ghost.frame.as_ref())
                    .is_none_or(|existing| existing.at != at)
            {
                let usage = if self.protected_inputs {
                    crate::FrameUse::Composition
                } else {
                    crate::FrameUse::Auxiliary
                };
                if let Some(frame) = P::retain_frame(&frame, usage) {
                    let imported = match self.importer.import_cached(&frame) {
                        Ok(Some(imported)) => Ok((imported, true)),
                        Ok(None) => self.importer.import(&frame).map(|i| (i, false)),
                        Err(err) => Err(err),
                    };
                    let (imported, cached) = match imported {
                        Ok(pair) => pair,
                        Err(err) => {
                            if self.gpu.is_lost() {
                                return Err(err);
                            }
                            isocast_diagnostics::diagnostic!(
                                "warn";
                                "isocastd: exiting source {id:?} skipped on GPU import error: {err:#}"
                            );
                            if let Some(ghost) = self.ghost_frames.get_mut(&id)
                                && ghost.frame.take().is_some()
                            {
                                moving = true;
                            }
                            list.set_ghost_picture(id, None);
                            continue;
                        }
                    };
                    let picture = imported.clone();
                    let grp = group(list, &self.gpu, &self.renderer, &imported, &picture, cached);
                    self.ghost_frames.insert(
                        id.clone(),
                        GhostFrame {
                            frame: Some(SourceFrame {
                                _frame: frame,
                                auxiliary: usage == crate::FrameUse::Auxiliary,
                                at,
                                imported,
                                picture,
                                group: grp,
                                cached,
                                stale: false,
                                filtered_at: tick,
                            }),
                            hold_only: false,
                            slot: slot_in_all.cloned(),
                        },
                    );
                    moving = true;
                }
            }
            let current = self
                .ghost_frames
                .get(&id)
                .and_then(|ghost| ghost.frame.as_ref());
            list.set_ghost_picture(
                id,
                current.map(|frame| (&frame.picture, frame.group.clone())),
            );
        }
        Ok(moving)
    }

    /// Work out how items part of the way through a show or hide
    /// transition look at `at` (finished ones are forgotten) and apply it
    /// to the draw list. Returns whether any is under way or just ended.
    fn update_looks(&mut self, at: Time) -> bool {
        self.items.retain(|_, change| change.progress(at) < 1.0);
        self.looks.clear();
        for (id, change) in &self.items {
            let (opacity, shift) = change
                .transition
                .look(change.showing, change.progress(at).max(0.0));
            self.looks.push((*id, ItemLook { opacity, shift }));
        }
        let changed = self
            .list
            .as_mut()
            .is_some_and(|list| list.apply_looks(&self.looks));
        changed || !self.looks.is_empty()
    }

    /// Encode drawing `scene` (on black; only black if `None`) into
    /// `target`.
    fn encode_scene(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        scene: Option<usize>,
        target: &wgpu::TextureView,
        tick: Time,
    ) {
        match (&mut self.list, scene) {
            (Some(list), Some(scene)) => {
                list.upload(encoder);
                list.encode(
                    &self.gpu,
                    &self.renderer,
                    encoder,
                    scene,
                    target,
                    &mut self.filters,
                    tick,
                );
            }
            _ => {
                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nothing on air"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
        }
    }

    /// Views of the luma and chroma planes of `canvas`, a frame from the
    /// pool, kept for the frames the pool recycles.
    fn target_views(
        &mut self,
        canvas: &P::Frame,
    ) -> Result<(wgpu::TextureView, wgpu::TextureView)> {
        self.count += 1;
        let Some((luma, chroma)) = self.importer.ycbcr_target_cached(canvas)? else {
            let (luma, chroma) = self.importer.ycbcr_target(canvas)?;
            let view = |texture: &wgpu::Texture| texture.create_view(&Default::default());
            return Ok((view(&luma), view(&chroma)));
        };
        let count = self.count;
        if let Some(target) = self.targets.iter_mut().find(|target| target.0 == luma) {
            target.3 = count;
            let views = (target.1.clone(), target.2.clone());
            // Rate-limited TTL sweep on hits so retired pool surfaces do not
            // stay pinned when every subsequent frame hits the cache.
            if count.saturating_sub(self.targets_pruned_at) >= 60 {
                self.targets_pruned_at = count;
                self.targets
                    .retain(|target| count.saturating_sub(target.3) < 600);
            }
            return Ok(views);
        }
        // Views of frames the pool no longer hands out go.
        self.targets_pruned_at = count;
        self.targets
            .retain(|target| count.saturating_sub(target.3) < 600);
        let views = (
            luma.create_view(&Default::default()),
            chroma.create_view(&Default::default()),
        );
        self.targets
            .push((luma, views.0.clone(), views.1.clone(), count));
        Ok(views)
    }

    /// Which sources the program shows at `tick`: of the scene on air and
    /// of the one it changes from, and a stinger's video while one runs
    /// (from a frame `ahead`, so its video has a frame's time to start).
    /// Fills `out` and returns true only when they may have changed since
    /// the last call.
    pub(super) fn visible(
        &mut self,
        on_air: Option<&OnAir>,
        ahead: Option<&OnAir>,
        tick: Time,
        out: &mut Vec<Arc<str>>,
    ) -> bool {
        self.prune_expired_exits(tick);
        // Only program canvases call `visible()`; warm `Transitions` before a
        // transition or while idle on multi-scene / shader-transition setups so
        // live recordings avoid a first-switch compile stall, while multiview
        // tiles, scene virtual cameras, and single-scene setups skip it.
        if self.transitions.is_none()
            && !self.is_tile
            && (on_air.is_some_and(|o| o.from.is_some())
                || ahead.is_some_and(|o| o.from.is_some())
                || (!self.protected_inputs
                    && self.inputs.as_ref().is_some_and(|inputs| {
                        !inputs.shader_transitions.is_empty() || inputs.compiled.list.len() > 1
                    })))
        {
            self.ensure_transitions();
        }
        let stinger = |on_air: Option<&OnAir>| {
            let changing = on_air?.from.as_ref()?;
            let TransitionKind::Stinger(stinger) = &changing.transition.kind else {
                return None;
            };
            Some((stinger_id(&stinger.file), changing.began))
        };
        self.note_starts(
            Feed::Program,
            [
                on_air.map(|on_air| &on_air.scene),
                on_air
                    .and_then(|on_air| on_air.from.as_ref())
                    .map(|changing| &changing.scene),
            ],
            tick,
        );
        let wanted = stinger(on_air).or_else(|| stinger(ahead));
        self.stinger = match (self.stinger.take(), wanted) {
            (_, None) => None,
            (Some(playing), Some((id, began))) if playing.id == id && playing.began == began => {
                Some(playing)
            }
            // The same video for another switch: off air for a tick, so it
            // starts again.
            (Some(playing), Some((id, _))) if playing.id == id => None,
            (_, Some((id, began))) => {
                // Frames of an earlier activation must not show in this
                // one, but another canvas may still be playing this file.
                if let Some(inputs) = &self.inputs
                    && let Some((_, slot)) = inputs.all.iter().find(|(slot, _)| *slot == id)
                {
                    slot.clear_if_inactive(&id);
                }
                Some(Playing {
                    id,
                    began,
                    since: tick,
                })
            }
        };
        let scene = self.scene(on_air.map(|on_air| &*on_air.scene));
        let from = on_air
            .and_then(|on_air| on_air.from.as_ref())
            .and_then(|changing| self.scene(Some(&changing.scene)));
        let key = OnAirKey {
            version: self.inputs.as_ref().map_or(0, |inputs| inputs.version),
            scene,
            from,
            stinger: self.stinger.as_ref().map(|playing| playing.began),
            exits: self.list.as_ref().map_or(0, DrawList::exit_generation),
            known: true,
        };
        if key == self.on_air {
            return false;
        }
        self.on_air = key;
        out.clear();
        if let Some(list) = &self.list {
            let compiled = list.compiled();
            // With what their masks show (#115): a mask's media plays and a
            // browser mask stays loaded while what it masks is on air.
            let masks = self
                .inputs
                .as_ref()
                .map_or(&[][..], |inputs| &inputs.masks[..]);
            let mut shown = Vec::new();
            for scene in [scene, from].into_iter().flatten() {
                for &source in &compiled.list[scene].sources {
                    need(&mut shown, masks, compiled, source, 0);
                }
            }
            for source in shown {
                let id = &compiled.sources[source as usize];
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
            for id in list.exit_sources() {
                if !out.contains(&id) {
                    out.push(id);
                }
            }
            for id in [scene, from]
                .into_iter()
                .flatten()
                .filter_map(|scene| self.inputs.as_ref()?.heard.get(scene))
                .flatten()
            {
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
        }
        if let Some(playing) = &self.stinger {
            out.push(playing.id.as_str().into());
        }
        true
    }

    /// Sources shown by `scene_id` (with their masks), using this compositor's
    /// adopted scenes.
    pub(super) fn scene_sources(&self, scene_id: &str, out: &mut Vec<Arc<str>>) {
        match &self.inputs {
            Some(scenes) => scenes_sources(scenes, [scene_id], out),
            None => out.clear(),
        }
    }

    /// Draw the transition `changing` to `scene` (from `from`; indexes)
    /// at `tick` for `feed` into the program's canvas: Move from both
    /// scenes' items, the others from both scenes drawn on canvases of
    /// their own.
    fn draw_transition(
        &mut self,
        feed: Feed,
        changing: &Changing,
        scene: Option<usize>,
        from: Option<usize>,
        tick: Time,
        limit: Time,
    ) -> Result<wgpu::SubmissionIndex> {
        let progress = changing.progress.clamp(0.0, 1.0);
        let kind = &changing.transition.kind;
        if let TransitionKind::Move(settings) = kind {
            let spec = transition::MoveSpec {
                began: changing.began,
                duration_ms: changing.transition.duration_ms,
                easing: settings.easing,
                stagger_ms: settings.stagger_ms,
                freeze_before: changing.transition.freeze_before,
            };
            if let Some(submission) = self.draw_move(feed, from, scene, spec, tick) {
                self.freeze_gate.clear();
                if let Some(transitions) = &mut self.transitions {
                    transitions.clear_feedback();
                }
                return Ok(submission);
            }
            self.move_tracker.clear();
            self.frozen_move = None;
        } else {
            self.move_tracker.clear();
            self.frozen_move = None;
        }
        let [(before, before_view), (after, after_view)] = self.scratch()?.clone();
        // If several switches arrive between ticks, the previous target
        // may never have been shown. Capture the last composite once as the
        // outgoing canvas. Move retargets its own layers above.
        let mut render_before = self.freeze_gate.should_render_before(
            feed as u8,
            changing.began,
            changing.transition.freeze_before || changing.interrupted,
        );
        let shown = &self.shown[feed as usize];
        if render_before
            && changing.interrupted
            && let (Some(picture), Some(frame)) = (&shown.picture, &shown.frame)
            && self
                .inputs
                .as_ref()
                .is_some_and(|s| s.version == shown.version)
        {
            let picture = picture.clone();
            // A cached import does not retain its pooled surface.
            let held = frame.clone();
            self.ensure_transitions();
            let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
            self.transitions
                .as_ref()
                .expect("initialized above")
                .encode_blit(&self.gpu, &mut encoder, &picture, &before);
            let commands = encoder.finish();
            commands.on_submitted_work_done(move || drop(held));
            self.gpu.queue.submit([commands]);
            render_before = false;
        }
        for (idx, (scene, view)) in [(from, &before_view), (scene, &after_view)]
            .into_iter()
            .enumerate()
        {
            if idx == 0 && !render_before {
                continue;
            }
            // Each scene animates on its own clock; their records are
            // written before each is drawn.
            if let Some(scene) = scene {
                self.animate(feed, scene, tick);
            }
            let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
            self.encode_scene(&mut encoder, scene, view, tick);
            self.gpu.queue.submit([encoder.finish()]);
        }
        if let TransitionKind::Keyframes(kf) = kind {
            let compiled = self.list.as_ref().map(|l| l.compiled().clone());
            let exit_set = kf.exit.as_deref().and_then(|id| {
                compiled
                    .as_deref()
                    .and_then(|c| c.keyframe_set(id))
                    .or_else(|| isocast_protocol::built_in_keyframes(id))
            });
            let enter_set = kf.enter.as_deref().and_then(|id| {
                compiled
                    .as_deref()
                    .and_then(|c| c.keyframe_set(id))
                    .or_else(|| isocast_protocol::built_in_keyframes(id))
            });
            let before_frame = GpuFrame {
                width: self.canvas.0,
                height: self.canvas.1,
                pixels: crate::gpu::GpuPixels::Premultiplied(before),
            };
            let after_frame = GpuFrame {
                width: self.canvas.0,
                height: self.canvas.1,
                pixels: crate::gpu::GpuPixels::Premultiplied(after),
            };
            let layers = transition::keyframe_transition_layers(
                Some(&before_frame),
                Some(&after_frame),
                exit_set,
                enter_set,
                kf.easing,
                changing.transition.duration_ms,
                progress,
                self.canvas,
            );
            if let Some(transitions) = &mut self.transitions {
                transitions.clear_feedback();
            }
            return Ok(self
                .renderer
                .render(&self.gpu, &self.picture, &layers, self.canvas));
        }
        let overlay_textures;
        let overlay = match kind {
            TransitionKind::Stinger(stinger) => match self.overlays(stinger.matte.is_some()) {
                Ok(textures) => {
                    overlay_textures = textures;
                    Some(self.stinger_overlay(
                        stinger,
                        changing,
                        limit,
                        &overlay_textures.0,
                        overlay_textures.1.as_ref(),
                    )?)
                }
                Err(err) => {
                    if self.gpu.is_lost() {
                        return Err(err);
                    }
                    isocast_diagnostics::diagnostic!(
                        "warn";
                        "isocastd: stinger overlay skipped on GPU allocation error: {err:#}"
                    );
                    Some(default_stinger_overlay(stinger, changing))
                }
            },
            _ => None,
        };
        self.ensure_transitions();
        let transitions = self.transitions.as_mut().expect("initialized above");
        if !matches!(kind, TransitionKind::Shader(_)) {
            transitions.clear_feedback();
        }
        Ok(transitions.draw_at(
            &self.gpu,
            &self.picture,
            &before,
            &after,
            kind,
            progress,
            overlay,
            self.canvas,
            changing.began,
            tick,
            false,
        ))
    }

    /// A stinger's video at `limit` for the transition `changing`, its
    /// picture (and matte) drawn on the `overlays`. The scenes switch
    /// behind it once the frame shown is past the cut point, so the cut
    /// keeps to the video even if it started late.
    fn stinger_overlay<'a>(
        &mut self,
        stinger: &Stinger,
        changing: &Changing,
        limit: Time,
        picture_tex: &'a wgpu::Texture,
        matte_tex: Option<&'a wgpu::Texture>,
    ) -> Result<Overlay<'a>> {
        let length = std::time::Duration::from_millis(changing.transition.duration_ms.into());
        let cut_point = stinger
            .cut_point_ms
            .map_or(length / 2, |ms| std::time::Duration::from_millis(ms.into()));
        let mut overlay = default_stinger_overlay(stinger, changing);
        let id = stinger_id(&stinger.file);
        let Some(playing) = self
            .stinger
            .as_ref()
            .filter(|playing| playing.id == id && playing.began == changing.began)
        else {
            return Ok(overlay);
        };
        // Its video plays from `since`; the frame for this moment of the
        // transition, or the newest yet if it started late.
        let wanted = playing.since + limit.saturating_since(changing.began);
        let since = playing.since;
        let Some((frame, at)) = self
            .inputs
            .as_ref()
            .and_then(|inputs| inputs.all.iter().find(|(slot, _)| *slot == id))
            .and_then(|(_, slot)| slot.peek_between(since, wanted))
        else {
            return Ok(overlay);
        };
        overlay.cut = at.saturating_since(since) >= cut_point;
        let usage = if self.protected_inputs {
            crate::FrameUse::Composition
        } else {
            crate::FrameUse::Auxiliary
        };
        let Some(frame) = P::retain_frame(&frame, usage) else {
            return Ok(overlay);
        };
        let frame = match self.importer.import(&frame) {
            Ok(frame) => frame,
            Err(err) => {
                if self.gpu.is_lost() {
                    return Err(err);
                }
                isocast_diagnostics::diagnostic!(
                    "warn";
                    "isocastd: stinger {id:?} frame skipped on GPU import error: {err:#}"
                );
                return Ok(overlay);
            }
        };
        let (width, height) = (frame.width, frame.height);
        let halves = stinger.matte.map(|matte| match matte.layout {
            MatteLayout::SideBySide => (
                Crop {
                    right: width - width / 2,
                    ..Crop::default()
                },
                Crop {
                    left: width / 2,
                    ..Crop::default()
                },
            ),
            MatteLayout::Stacked => (
                Crop {
                    bottom: height - height / 2,
                    ..Crop::default()
                },
                Crop {
                    top: height / 2,
                    ..Crop::default()
                },
            ),
        });
        let whole = Rect {
            x: 0.0,
            y: 0.0,
            width: self.canvas.0 as f32,
            height: self.canvas.1 as f32,
        };
        let (picture, matte) = match halves {
            Some((picture, matte)) => (picture, Some(matte)),
            None => (Crop::default(), None),
        };
        let layer = Layer::rect(&frame, picture, whole, 1.0);
        self.renderer.render_on(
            &self.gpu,
            picture_tex,
            &[layer],
            self.canvas,
            wgpu::Color::TRANSPARENT,
        );
        overlay.picture = Some(picture_tex);
        if let (Some(matte), Some(matte_tex)) = (matte, matte_tex) {
            let layer = Layer::rect(&frame, matte, whole, 1.0);
            self.renderer.render_on(
                &self.gpu,
                matte_tex,
                &[layer],
                self.canvas,
                wgpu::Color::TRANSPARENT,
            );
            overlay.matte = Some(matte_tex);
        }
        Ok(overlay)
    }

    /// Draw a Move `t` (eased) of the way from scene `from` to `to`
    /// (indexes), each animated at `tick` for `feed`, into the program's
    /// canvas; `None` if the scenes' layers can't be told apart (it then
    /// fades).
    fn draw_move(
        &mut self,
        feed: Feed,
        from: Option<usize>,
        to: Option<usize>,
        spec: transition::MoveSpec,
        tick: Time,
    ) -> Option<wgpu::SubmissionIndex> {
        let (from, to) = (from?, to?);
        let starts = [from, to].map(|scene| self.start(feed, scene, tick));
        let epoch = self.epoch;
        let list = self.list.as_mut()?;
        let compiled = list.compiled().clone();
        // Move interpolates individual layers, so it can't preserve a
        // filter on the whole picture. Use the existing composite fade.
        if [from, to]
            .iter()
            .any(|&i| compiled.list[i].filter_key.is_some())
        {
            return None;
        }
        // Each source's picture, where layers look for them.
        let frames: Vec<(&str, GpuFrame)> = self
            .frames
            .iter()
            .enumerate()
            .filter_map(|(index, frame)| {
                let frame = frame.as_ref()?;
                Some((&*compiled.sources[index], frame.picture.clone()))
            })
            .collect();
        let mut nested = Vec::new();
        for (scene, start) in [from, to].into_iter().zip(starts) {
            list.zoom(scene, self.zoomed_at, &self.zooming);
            list.animate(scene, tick, start, epoch);
            let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
            list.upload(&mut encoder);
            list.encode_nested(
                &self.gpu,
                &self.renderer,
                &mut encoder,
                scene,
                &mut self.filters,
                tick,
            );
            self.gpu.queue.submit([encoder.finish()]);
            nested.push(
                compiled.list[scene]
                    .nested
                    .iter()
                    .filter_map(|&index| {
                        let canvas = list.canvas_frame(index as usize)?;
                        Some((compiled.list[index as usize].id.to_string(), canvas))
                    })
                    .collect::<Vec<_>>(),
            );
        }
        // Content items' pictures, by their paths.
        let contents: Vec<(String, GpuFrame)> = compiled
            .content_paths
            .iter()
            .filter_map(|(path, index)| Some((path.clone(), list.content_frame(*index as usize)?)))
            .collect();
        let identified = |scene_idx: usize, nested, is_exit: bool| {
            let scene = &compiled.scenes[scene_idx];
            let layers = crate::scene::layers(scene, &frames, nested, &contents, Affine::IDENTITY);
            let identities = transition::identities(scene);
            if identities.len() != layers.len() {
                return None;
            }
            let list_scene = &compiled.list[scene_idx];
            let first = list_scene.nodes.start;
            let nodes = &compiled.nodes[list_scene.nodes.clone()];
            let mut shown = vec![false; nodes.len()];
            let mut anims = Vec::with_capacity(layers.len());
            for (offset, node) in nodes.iter().enumerate() {
                let parent = node.parent.is_none_or(|p| shown[p - first]);
                shown[offset] = parent && node.visible;
                if !shown[offset] {
                    continue;
                }
                let anim_idx = if is_exit { node.exit } else { node.enter };
                anims.push(anim_idx.map(|i| compiled.item_anims[i as usize].clone()));
            }
            if anims.len() != layers.len() {
                return None;
            }
            Some(
                identities
                    .into_iter()
                    .zip(layers)
                    .zip(anims)
                    .map(|((identity, layer), anim)| transition::MoveEntry {
                        identity,
                        layer,
                        anim,
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let mut before = identified(from, &nested[0], true)?;
        let mut after = identified(to, &nested[1], false)?;
        // Animated items move as their animations have them.
        list.animate_layers(from, before.iter_mut().map(|entry| &mut entry.layer));
        list.animate_layers(to, after.iter_mut().map(|entry| &mut entry.layer));
        list.zoom_layers(from, before.iter_mut().map(|entry| &mut entry.layer));
        list.zoom_layers(to, after.iter_mut().map(|entry| &mut entry.layer));
        // When `freeze_before` is set, capture each outgoing layer's frame
        // into an owned texture on tick 0 so outgoing video stays frozen while
        // incoming layers run live.
        if spec.freeze_before {
            let need_capture = self
                .frozen_move
                .as_ref()
                .is_none_or(|frozen| frozen.began != spec.began);
            if need_capture {
                let mut frames = Vec::with_capacity(before.len());
                for entry in &before {
                    let captured = if let Some(frame) = entry.layer.frame
                        && frame.width > 0
                        && frame.height > 0
                    {
                        match crate::scene::canvas_texture(
                            &self.gpu,
                            self.renderer.format(),
                            (frame.width, frame.height),
                        ) {
                            Ok(tex) => {
                                let copy = Layer::full(frame, frame.width, frame.height);
                                self.renderer.render_on(
                                    &self.gpu,
                                    &tex,
                                    &[copy],
                                    (frame.width, frame.height),
                                    wgpu::Color::TRANSPARENT,
                                );
                                Some(GpuFrame {
                                    width: frame.width,
                                    height: frame.height,
                                    pixels: crate::gpu::GpuPixels::Premultiplied(tex),
                                })
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    frames.push((entry.identity.clone(), captured));
                }
                self.frozen_move = Some(FrozenMove {
                    began: spec.began,
                    frames,
                });
            }
            if let Some(frozen) = &self.frozen_move {
                for (idx, entry) in before.iter_mut().enumerate() {
                    let matched = frozen
                        .frames
                        .get(idx)
                        .filter(|(id, _)| id == &entry.identity)
                        .and_then(|(_, frame)| frame.as_ref())
                        .or_else(|| {
                            entry.identity.has_key().then(|| {
                                frozen
                                    .frames
                                    .iter()
                                    .find(|(id, _)| id == &entry.identity)
                                    .and_then(|(_, frame)| frame.as_ref())
                            })?
                        });
                    if let Some(frame) = matched {
                        entry.layer.frame = Some(frame);
                    }
                }
            }
        } else {
            self.frozen_move = None;
        }
        let layers = self.move_tracker.evaluate(spec, tick, before, after);
        Some(
            self.renderer
                .render(&self.gpu, &self.picture, &layers, self.canvas),
        )
    }

    fn overlays(&mut self, need_matte: bool) -> Result<(wgpu::Texture, Option<wgpu::Texture>)> {
        let (gpu, canvas) = (&self.gpu, self.canvas);
        let format = self.renderer.format();
        if self.overlays[0].is_none() {
            self.overlays[0] = Some(crate::scene::canvas_texture(gpu, format, canvas)?);
        }
        if need_matte {
            if self.overlays[1].is_none() {
                self.overlays[1] = Some(crate::scene::canvas_texture(gpu, format, canvas)?);
            }
        } else {
            self.overlays[1] = None;
        }
        let picture = self.overlays[0].clone().expect("initialized above");
        let matte = if need_matte {
            self.overlays[1].clone()
        } else {
            None
        };
        Ok((picture, matte))
    }

    fn scratch(&mut self) -> Result<&[(wgpu::Texture, wgpu::TextureView); 2]> {
        let (gpu, canvas) = (&self.gpu, self.canvas);
        let format = self.renderer.format();
        if self.scratch.is_none() {
            let make = || -> Result<(wgpu::Texture, wgpu::TextureView)> {
                let texture = crate::scene::canvas_texture(gpu, format, canvas)?;
                let view = texture.create_view(&Default::default());
                Ok((texture, view))
            };
            self.scratch = Some([make()?, make()?]);
        }
        Ok(self.scratch.as_ref().expect("initialized above"))
    }
}

impl<P: Platform> Drop for Compositor<P> {
    fn drop(&mut self) {
        // Also covers a scene disappearing or a contained worker failure.
        // On timeout InFlight cancels delivery, but GPU callbacks retain
        // the native buffers until it is actually safe to release them.
        let _ = self.in_flight.drain();
    }
}

fn default_stinger_overlay<'a>(stinger: &Stinger, changing: &Changing) -> Overlay<'a> {
    let length = std::time::Duration::from_millis(changing.transition.duration_ms.into());
    let cut_point = stinger
        .cut_point_ms
        .map_or(length / 2, |ms| std::time::Duration::from_millis(ms.into()));
    Overlay {
        picture: None,
        matte: None,
        cut: changing.progress * length.as_secs_f32() >= cut_point.as_secs_f32(),
        invert: stinger.matte.is_some_and(|matte| matte.invert),
    }
}

/// Clear delayed frames, shader feedback, and cached masks for `id` and for
/// any scene in `compiled` that displays `source`. Returns `true` if `id`'s
/// own cached mask picture was removed.
fn forget_source_filters(
    filters: &mut Filters,
    compiled: &CompiledScenes,
    source: u32,
    id: &str,
) -> bool {
    let removed = filters.forget_source(id);
    for scene in &compiled.list {
        if scene.sources.contains(&source) {
            if let Some(key) = &scene.filter_key {
                filters.forget_source(key);
            }
            filters.retain_masks(|k| !matches!(k, MaskKey::Scene(s) if s.as_str() == &*scene.id));
        }
    }
    removed
}

/// Whether `node_id` (and every ancestor in `scene`) is currently visible or
/// mid show/hide transition in `items`.
fn node_is_shown(
    compiled: &CompiledScenes,
    scene: usize,
    node_id: NodeId,
    items: &HashMap<NodeId, ItemChange>,
) -> bool {
    let Some(mut idx) = compiled.list[scene]
        .nodes
        .clone()
        .find(|&ni| compiled.nodes[ni].id == node_id)
    else {
        return false;
    };
    loop {
        let node = &compiled.nodes[idx];
        if !node.visible && !items.contains_key(&node.id) {
            return false;
        }
        match node.parent {
            Some(parent) => idx = parent,
            None => return true,
        }
    }
}

/// What `to_ycbcr` reads `picture` through, if there is a conversion.
fn bind(gpu: &Gpu, to_ycbcr: Option<&ToYCbCr>, picture: &wgpu::Texture) -> Option<wgpu::BindGroup> {
    to_ycbcr.map(|to_ycbcr| to_ycbcr.bind(gpu, picture))
}

/// Collect every source id shown by `scene_ids` in `scenes`, including sources
/// read only through source or scene masks.
pub(super) fn scenes_sources<F>(
    scenes: &ProgramScenes<F>,
    scene_ids: impl IntoIterator<Item = impl AsRef<str>>,
    out: &mut Vec<Arc<str>>,
) {
    out.clear();
    let compiled = &scenes.compiled;
    let mut shown = Vec::new();
    for id in scene_ids {
        let Some(scene) = compiled.scene_index(Some(id.as_ref())) else {
            continue;
        };
        for &source in &compiled.list[scene].sources {
            need(&mut shown, &scenes.masks, compiled, source, 0);
        }
    }
    for source in shown {
        let id = &compiled.sources[source as usize];
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
}

/// Collect `source_id` together with any sources its masks read in `scenes`.
pub(super) fn source_with_masks<F>(
    scenes: Option<&ProgramScenes<F>>,
    source_id: &str,
    out: &mut Vec<Arc<str>>,
) {
    if !out.iter().any(|existing| &**existing == source_id) {
        out.push(Arc::from(source_id));
    }
    let Some(scenes) = scenes else {
        return;
    };
    let compiled = &scenes.compiled;
    let Some(source) = compiled.source_index(source_id) else {
        return;
    };
    let mut shown = Vec::new();
    need(&mut shown, &scenes.masks, compiled, source, 0);
    for source in shown {
        let id = &compiled.sources[source as usize];
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
}

/// Add source `source` (an index) to `needed`, after what its masks show
/// (`masks`, by source index), each once.
fn need(
    needed: &mut Vec<u32>,
    masks: &[Vec<MaskUse>],
    compiled: &CompiledScenes,
    source: u32,
    depth: u32,
) {
    if needed.contains(&source) || depth > isocast_protocol::MAX_MASK_DEPTH {
        return;
    }
    for &used in masks.get(source as usize).into_iter().flatten() {
        match used {
            MaskUse::Source(mask) => need(needed, masks, compiled, mask, depth + 1),
            MaskUse::Scene(scene) => {
                for &shown in &compiled.list[scene as usize].sources {
                    need(needed, masks, compiled, shown, depth + 1);
                }
            }
        }
    }
    if !needed.contains(&source) {
        needed.push(source);
    }
}

/// The largest picture (by its last frame) of the sources mask `used`
/// masks (`masks`, by source index), if any has one yet.
fn largest<F>(
    frames: &[Option<SourceFrame<F>>],
    masks: &[Vec<MaskUse>],
    used: MaskUse,
) -> Option<(u32, u32)> {
    masks
        .iter()
        .zip(frames)
        .filter(|(uses, _)| uses.contains(&used))
        .filter_map(|(_, frame)| frame.as_ref())
        .map(|frame| (frame.imported.width, frame.imported.height))
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

/// What a source mask reads, as the filters know it.
fn mask_key(compiled: &CompiledScenes, used: MaskUse) -> MaskKey {
    match used {
        MaskUse::Source(index) => MaskKey::Source(compiled.sources[index as usize].to_string()),
        MaskUse::Scene(index) => MaskKey::Scene(compiled.list[index as usize].id.to_string()),
    }
}

/// `imported` through `filters` (none: as it is).
fn filtered(
    filters: &mut Filters,
    gpu: &Gpu,
    renderer: &Renderer,
    id: &str,
    imported: &GpuFrame,
    list: &[Filter],
    at: Time,
) -> GpuFrame {
    if list.is_empty() {
        return imported.clone();
    }
    filters.apply(gpu, renderer, id, imported.clone(), list, at)
}

/// What samples `picture`, made from `imported` (`cached`: its textures
/// stay the same for its surface): kept while its textures stay the same
/// (a cached import, or a filter's canvas), else made for this frame.
fn group(
    list: &mut DrawList,
    gpu: &Gpu,
    renderer: &Renderer,
    imported: &GpuFrame,
    picture: &GpuFrame,
    cached: bool,
) -> wgpu::BindGroup {
    let filtered = picture.planes().0 != imported.planes().0;
    match cached || filtered {
        true => list.group(gpu, renderer, picture),
        false => renderer.frame_group(gpu, picture),
    }
}
