//! Compiled scenes adopted on a GPU: their draw records in one storage
//! buffer (and their clips in another), uploaded when adopted and
//! afterwards only where a record changes (a source's picture changes
//! size or format, a show or hide transition or an animation runs), and
//! drawn into render passes without creating anything: canvases for nested
//! scenes are kept, and bind groups are cached by texture.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use isocast_protocol::SceneItem;
use isocast_protocol::zoom::ZoomedItem;

use crate::Time;
use crate::animate::{
    AnimatedItem, Clocks, ExitingDraw, ExitingSample, ItemSnapshot, MotionState, Values,
    apply_style_props,
};
use crate::compiled::{CompiledScenes, NodeId, Sample};
use crate::filter::Filters;
use crate::gpu::{Gpu, GpuFrame};
use crate::picture::Picture;
use crate::render::{
    self, Affine, ClipRecord, Layer, LayerClip, Mode, Record, RecordBuffer, Renderer, TexelKind,
    Texels, record_bytes,
};
use crate::scene::{ItemLook, canvas_texture, push_item_path};
use crate::zoom::{Motion, Zoom, Zooming};

/// How many ticks and how long a cached bind group lives on unused.
const GROUP_TTL: u64 = 120;
const GROUP_AGE: Duration = Duration::from_secs(2);
/// Upper bound on cached bind groups (kept >= 64 so pooled surfaces do not
/// thrash across multi-source scenes).
const MAX_GROUPS: usize = 128;

/// The size of the staging buffers record uploads go through (a write
/// bigger than one gets one of its own, kept for later writes too).
const STAGING_CHUNK: u64 = 16 * 1024;

/// Current binding of one `CompiledScenes::temporal` entry.
#[derive(Clone)]
enum TemporalPicture {
    /// Never written by `set_temporal_picture` (single-instant snapshots):
    /// falls back to the source's live picture.
    Unset,
    /// Explicitly cleared by `set_temporal_picture(_, None)` (empty ring,
    /// OOM, or cleared screen): draws fill/blank, never live pixels.
    Blank,
    /// Sampled from the temporal ring buffer.
    Bound(Texels, wgpu::BindGroup),
}

pub(crate) struct DrawList {
    compiled: Arc<CompiledScenes>,
    /// Optional smaller raster for monitor-only nested scenes. Records,
    /// crop and layout still use the compiled canvas's coordinates.
    raster_size: Option<(u32, u32)>,
    /// The records as drawn: the compiled ones, rewritten for the pictures
    /// drawn and the transitions running.
    records: Vec<Record>,
    bytes: Vec<u8>,
    /// Records changed since they were last uploaded.
    dirty: Option<(usize, usize)>,
    /// Counts record changes, so a picture drawn earlier can tell it is
    /// out of date.
    generation: u64,
    buffer: RecordBuffer,
    state: Vec<DrawState>,
    /// Each source's picture this frame (by source index): its texels and
    /// the bind group that samples it.
    pictures: Vec<Option<(Texels, wgpu::BindGroup)>>,
    /// The draws that show each source, by source index.
    by_source: Vec<Vec<usize>>,
    /// Per-item temporal pictures (by index in `CompiledScenes::temporal`).
    temporal_pictures: Vec<TemporalPicture>,
    /// The draws that show each temporal entry, by temporal index.
    by_temporal: Vec<Vec<usize>>,
    /// Canvases of scenes shown inside others, by scene index, made on
    /// first use.
    canvases: Vec<Option<Canvas>>,
    /// The pass each canvas was last drawn in.
    drawn: Vec<u64>,
    pass: u64,
    /// Each node's opacity and whether it is shown, while transitions run.
    nodes: Vec<(f32, bool)>,
    /// Transitions changed the records last time they were applied.
    looking: bool,
    /// Draws made since [`DrawList::take_draws`].
    draws: u32,
    /// Bind groups of pictures whose textures stay the same (kept per
    /// surface by the importer, or a filter's canvas), by their first
    /// plane.
    groups: HashMap<wgpu::Texture, Group>,
    group_seq: u64,
    groups_pruned: Instant,
    tick: u64,
    /// Content items' pictures as textures, by content index.
    contents: Vec<Option<Arc<ContentTexture>>>,
    /// The textures of the content adopted, by picture key: made when a
    /// compiled scene first shows a picture, kept while the scenes adopted
    /// show it.
    content_textures: HashMap<u64, Arc<ContentTexture>>,
    /// Each node's transform and the opacity animations give it (which
    /// multiplies its own), as last evaluated; kept up to date for the
    /// nodes animations touch.
    moved: Vec<(Affine, f32)>,
    /// Each animated item's values, as last evaluated.
    values: Vec<Values>,
    /// The clip records as drawn (animations move them).
    clips: Vec<ClipRecord>,
    /// Clip records changed since they were last uploaded.
    clips_dirty: Option<(usize, usize)>,
    /// Whether each item is shown and since when (for animations on the
    /// `shown` clock), by node id, kept from one adoption to the next.
    shown: Vec<Shown>,
    /// Counts adoptions, so a node id missing from the scenes before reads
    /// as not shown.
    adoptions: u64,
    /// Animated properties evaluated since [`DrawList::take_animated`].
    animated: u32,
    /// Staging buffers that changed records go to the GPU through, mapped
    /// again once the GPU has copied them: no buffer is made per frame
    /// however many records animations rewrite.
    staging: wgpu::util::StagingBelt,
    /// Per-item `animate_changes`, `enter` and `exit` state.
    motion: MotionState,
    /// Content textures kept alive while exiting items still draw them.
    exit_content_textures: HashMap<u64, Arc<ContentTexture>>,
    /// Live source pictures for exiting items whose sources left `compiled`.
    ghost_pictures: HashMap<Arc<str>, (Texels, wgpu::BindGroup)>,
    /// Per-node show/hide `ItemLook` opacity and visibility.
    node_look_opacity: Vec<f32>,
    node_look_shown: Vec<bool>,
    /// How each item zoomed to the mouse moves, by node id, and whether any
    /// record is written zoomed.
    zooms: HashMap<NodeId, Motion>,
    zoomed: bool,
}

/// Whether an item (by node id) is shown, and since when.
#[derive(Clone, Copy, Default)]
struct Shown {
    /// The adoption that last saw it, and whether it was shown (it and the
    /// items it is inside are visible) then.
    seen: u64,
    shown: bool,
    since: Option<Time>,
}

/// A content item's picture on the GPU.
struct ContentTexture {
    texture: wgpu::Texture,
    texels: Texels,
    group: wgpu::BindGroup,
}

/// A cached bind group.
struct Group {
    plane1: wgpu::Texture,
    group: wgpu::BindGroup,
    used: u64,
    used_at: Instant,
    seq: u64,
}

/// A canvas a scene shown inside others is drawn on.
struct Canvas {
    view: wgpu::TextureView,
    /// What draws of it sample.
    group: wgpu::BindGroup,
}

impl Canvas {
    fn new(gpu: &Gpu, renderer: &Renderer, texture: &wgpu::Texture) -> Self {
        Self {
            view: texture.create_view(&Default::default()),
            group: renderer.planes_group(gpu, texture, texture),
        }
    }
}

/// What a draw's record was last written for.
#[derive(Clone, Copy)]
struct DrawState {
    texels: Option<Texels>,
    opacity: f32,
    shift: [f32; 2],
    /// It is drawn: its items are shown, it has some opacity and a size.
    shown: bool,
    /// Its crop leaves nothing of its picture.
    empty: bool,
    zoom: Option<Zoom>,
}

impl DrawList {
    /// `compiled`, adopted at `at`: its records uploaded.
    pub(crate) fn new(
        gpu: &Gpu,
        renderer: &Renderer,
        compiled: Arc<CompiledScenes>,
        at: Time,
    ) -> Self {
        let buffer = renderer.record_buffer(gpu, compiled.records.len(), compiled.clips.len());
        let mut list = Self {
            compiled: compiled.clone(),
            raster_size: None,
            records: Vec::new(),
            bytes: Vec::new(),
            dirty: None,
            generation: 0,
            buffer,
            state: Vec::new(),
            pictures: Vec::new(),
            by_source: Vec::new(),
            temporal_pictures: Vec::new(),
            by_temporal: Vec::new(),
            canvases: Vec::new(),
            drawn: Vec::new(),
            pass: 0,
            nodes: Vec::new(),
            looking: false,
            draws: 0,
            groups: HashMap::new(),
            group_seq: 0,
            groups_pruned: Instant::now(),
            tick: 0,
            contents: Vec::new(),
            content_textures: HashMap::new(),
            moved: Vec::new(),
            values: Vec::new(),
            clips: Vec::new(),
            clips_dirty: None,
            shown: Vec::new(),
            adoptions: 0,
            animated: 0,
            staging: wgpu::util::StagingBelt::new(gpu.device.clone(), STAGING_CHUNK),
            motion: MotionState::default(),
            exit_content_textures: HashMap::new(),
            ghost_pictures: HashMap::new(),
            node_look_opacity: Vec::new(),
            node_look_shown: Vec::new(),
            zooms: HashMap::new(),
            zoomed: false,
        };
        list.adopt(gpu, renderer, compiled, at);
        list
    }

    /// Make textures of `compiled`'s content pictures, keeping those of
    /// pictures already adopted. A new picture the size of one no longer
    /// shown is drawn into its texture (text changing in a fixed box, a
    /// counter: no texture made per change); the rest are let go. Returns
    /// `(wrote, dropped)`: whether it queued any texture write, and whether
    /// it let go of any unused texture.
    fn adopt_contents(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        compiled: &CompiledScenes,
    ) -> (bool, bool) {
        self.contents.clear();
        let mut old = std::mem::take(&mut self.content_textures);
        let mut textures = HashMap::with_capacity(compiled.contents.len());
        for content in &compiled.contents {
            if let Some(texture) = old.remove(&content.key) {
                textures.insert(content.key, texture);
            }
        }
        // Never overwrite a texture still referenced by an active exit
        // animation (or any other shared owner).
        let mut spare: Vec<Arc<ContentTexture>> = old
            .into_iter()
            .filter(|(key, texture)| {
                !self.exit_content_textures.contains_key(key) && Arc::strong_count(texture) == 1
            })
            .map(|(_, texture)| texture)
            .collect();
        let mut wrote = false;
        self.contents = compiled
            .contents
            .iter()
            .map(|content| {
                let picture = content.picture.as_ref()?;
                if let Some(texture) = textures.get(&content.key) {
                    return Some(texture.clone());
                }
                let size = (picture.width, picture.height);
                let texture = match spare
                    .iter()
                    .position(|spare| (spare.texels.width, spare.texels.height) == size)
                {
                    Some(at) => {
                        let texture = spare.swap_remove(at);
                        write_picture(gpu, &texture.texture, picture);
                        wrote = true;
                        texture
                    }
                    None => match content_texture(gpu, renderer, picture) {
                        Ok(texture) => {
                            wrote = true;
                            Arc::new(texture)
                        }
                        Err(err) => {
                            isocast_diagnostics::diagnostic!(
                                "warn";
                                "isocastd: skipping oversized content picture: {err:#}"
                            );
                            return None;
                        }
                    },
                };
                textures.insert(content.key, texture.clone());
                Some(texture)
            })
            .collect();
        let dropped = !spare.is_empty();
        self.content_textures = textures;
        (wrote, dropped)
    }

    /// Content `content`'s picture (a content index), as a picture for
    /// [`crate::scene::layers`].
    pub(crate) fn content_frame(&self, content: usize) -> Option<GpuFrame> {
        let texture = self.contents.get(content)?.as_ref()?;
        Some(GpuFrame {
            width: texture.texels.width,
            height: texture.texels.height,
            pixels: crate::gpu::GpuPixels::Rgb(texture.texture.clone()),
        })
    }

    /// Draw `compiled` from now on (from `at`), keeping canvases (by scene
    /// id), cached bind groups and the buffer if it is big enough.
    pub(crate) fn adopt(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        compiled: Arc<CompiledScenes>,
        at: Time,
    ) {
        let had_old = self.adoptions > 0;
        let old = std::mem::replace(&mut self.compiled, compiled.clone());
        self.motion.zooms.clear();
        if self.zoomed {
            let zooms = self.state.iter().map(|state| state.zoom);
            self.motion.zooms.extend(zooms);
        }
        self.motion.adopt(had_old.then_some(&*old), &compiled, at);
        let mut dropped_canvases = false;
        let mut canvases: Vec<Option<Canvas>> = compiled.list.iter().map(|_| None).collect();
        for (index, scene) in old.list.iter().enumerate() {
            if let Some(canvas) = self.canvases.get_mut(index).and_then(Option::take) {
                if compiled.canvas == old.canvas
                    && let Some(new) = compiled.list.iter().position(|s| s.id == scene.id)
                    && compiled.list[new].filter_key == scene.filter_key
                {
                    canvases[new] = Some(canvas);
                } else {
                    dropped_canvases = true;
                }
            }
        }
        dropped_canvases |= self.canvases.iter().any(Option::is_some);
        self.canvases = canvases;
        self.drawn = vec![0; compiled.list.len()];
        self.records = compiled.records.clone();
        let mut next_record = self.records.len();
        for exit in &mut self.motion.exits {
            for draw in &mut exit.draws {
                draw.record_index = next_record;
                next_record += 1;
            }
        }
        self.records.resize(next_record, [[0.0; 4]; 17]);
        let reallocated = self.buffer.capacity < self.records.len()
            || self.buffer.clip_capacity < compiled.clips.len();
        if reallocated {
            self.buffer = renderer.record_buffer(gpu, self.records.len(), compiled.clips.len());
        }
        // Clips change with the scenes, and as animations move them. Skip the
        // blit when the buffer already holds the exact same clip records.
        let clips_changed = !compiled.clips.is_empty()
            && (reallocated || self.clips_dirty.is_some() || self.clips != compiled.clips);
        self.clips.clone_from(&compiled.clips);
        self.clips_dirty = None;
        if clips_changed && !gpu.is_lost() {
            record_bytes(&compiled.clips, &mut self.bytes);
            gpu.queue.write_buffer(&self.buffer.clips, 0, &self.bytes);
        }
        self.moved = compiled
            .nodes
            .iter()
            .map(|node| (node.transform, 1.0))
            .collect();
        self.values = compiled
            .animations
            .items
            .iter()
            .map(|item| item.base)
            .collect();
        self.note_shown(&compiled, at);
        self.state = compiled
            .draws
            .iter()
            .map(|draw| DrawState {
                texels: None,
                opacity: draw.placed.opacity,
                shift: [0.0; 2],
                shown: !draw.hidden && !draw.placed.is_empty(),
                empty: false,
                zoom: None,
            })
            .collect();
        self.pictures = vec![None; compiled.sources.len()];
        self.by_source = vec![Vec::new(); compiled.sources.len()];
        self.temporal_pictures = vec![TemporalPicture::Unset; compiled.temporal.len()];
        self.by_temporal = vec![Vec::new(); compiled.temporal.len()];
        self.nodes = vec![(1.0, true); compiled.nodes.len()];
        self.node_look_opacity = vec![1.0; compiled.nodes.len()];
        self.node_look_shown = vec![false; compiled.nodes.len()];
        self.looking = false;
        // Clone (don't remove) content textures referenced by active exiting
        // items BEFORE `adopt_contents` recycles removed same-size textures,
        // so live items sharing a key keep reusing them and exiting ghosts
        // are never overwritten with new pixels. Also drop expired exit,
        // ghost and group references before waking the completion thread.
        let exit_keys = self.motion.exit_content_keys();
        let mut retained = HashMap::with_capacity(exit_keys.len());
        for key in exit_keys {
            if let Some(tex) = self
                .content_textures
                .get(&key)
                .or_else(|| self.exit_content_textures.get(&key))
            {
                retained.insert(key, tex.clone());
            }
        }
        let prev_exits = std::mem::replace(&mut self.exit_content_textures, retained);
        let dropped_exits = prev_exits
            .keys()
            .any(|key| !self.exit_content_textures.contains_key(key));
        drop(prev_exits);
        let exit_sources = self.motion.exit_sources();
        let prev_ghosts = self.ghost_pictures.len();
        self.ghost_pictures.retain(|id, _| {
            compiled.source_index(id).is_none() && exit_sources.iter().any(|s| s == id)
        });
        let dropped_ghosts = self.ghost_pictures.len() < prev_ghosts;
        let prev_groups = self.groups.len();
        self.prune_groups(Instant::now());
        let dropped_groups = self.groups.len() < prev_groups;
        // Writes to the queue wait for a submission, and textures let go of
        // wait for the device to be polled: a program that isn't drawn adopts
        // scenes all the same. Poll on the contained completion thread rather
        // than calling `device.poll` directly (which panics on device loss).
        let (wrote_contents, dropped_contents) = self.adopt_contents(gpu, renderer, &compiled);
        if !gpu.is_lost() {
            if wrote_contents || clips_changed {
                gpu.flush();
            } else if dropped_contents
                || dropped_exits
                || dropped_ghosts
                || dropped_groups
                || dropped_canvases
            {
                gpu.nudge();
            }
        }
        let canvas = Texels {
            width: compiled.canvas.0,
            height: compiled.canvas.1,
            kind: TexelKind::Premultiplied,
        };
        for (index, draw) in compiled.draws.iter().enumerate() {
            match draw.sample {
                Sample::Source(source) if !draw.shadow => {
                    self.by_source[source as usize].push(index);
                }
                Sample::Temporal(temporal) if !draw.shadow => {
                    self.by_temporal[temporal as usize].push(index);
                }
                // Canvases are canvas-sized, so their records are known now.
                Sample::Scene(_) if !draw.shadow => {
                    self.state[index].texels = Some(canvas);
                    self.rewrite(index);
                }
                // So are content's pictures, which only change with the
                // scenes.
                Sample::Content(content) if !draw.shadow => {
                    if let Some(texture) = &self.contents[content as usize] {
                        self.state[index].texels = Some(texture.texels);
                        self.rewrite(index);
                    }
                }
                _ => {}
            }
        }
        self.dirty = (!self.records.is_empty()).then_some((0, self.records.len()));
        self.generation += 1;
    }

    pub(crate) fn compiled(&self) -> &Arc<CompiledScenes> {
        &self.compiled
    }

    /// Note which of `compiled`'s items are shown (they and the items they
    /// are inside are visible): one that wasn't shown in the scenes before
    /// (or wasn't in them) is shown from `at`.
    fn note_shown(&mut self, compiled: &CompiledScenes, at: Time) {
        let before = self.adoptions;
        self.adoptions += 1;
        let now = self.adoptions;
        let most = compiled.nodes.iter().map(|node| node.id).max();
        if let Some(most) = most
            && self.shown.len() <= most as usize
        {
            self.shown.resize(most as usize + 1, Shown::default());
        }
        // Parents come before their children, so their `nodes` entry is
        // already this adoption's.
        for node in &compiled.nodes {
            let parent = node
                .parent
                .is_none_or(|parent| self.shown[compiled.nodes[parent].id as usize].shown);
            let shown = parent && node.visible;
            let entry = &mut self.shown[node.id as usize];
            let was = entry.seen == before && entry.shown;
            if shown && (!was || entry.since.is_none()) {
                entry.since = Some(at);
            }
            entry.seen = now;
            entry.shown = shown;
        }
    }

    /// Video source ids currently kept alive by exiting items.
    pub(crate) fn exit_sources(&self) -> Vec<Arc<str>> {
        self.motion.exit_sources()
    }

    /// End every `exit` animation now, without drawing the rest of it.
    pub(crate) fn end_exits(&mut self) {
        if self.motion.exits.is_empty() {
            return;
        }
        self.motion.exits.clear();
        self.motion.exit_generation += 1;
        self.generation += 1;
        self.exit_content_textures.clear();
        self.ghost_pictures.clear();
    }

    /// Generation counter for active exiting items (changes when an exit
    /// starts or finishes).
    pub(crate) fn exit_generation(&self) -> u64 {
        self.motion.exit_generation
    }

    /// Set the live picture for a source referenced by an exiting item.
    pub(crate) fn set_ghost_picture(
        &mut self,
        source: Arc<str>,
        picture: Option<(&GpuFrame, wgpu::BindGroup)>,
    ) {
        match picture {
            Some((frame, group)) if self.compiled.source_index(&source).is_none() => {
                let texels = frame.texels();
                let changed =
                    self.ghost_pictures
                        .get(&source)
                        .is_none_or(|(prev_texels, prev_group)| {
                            *prev_texels != texels || *prev_group != group
                        });
                self.ghost_pictures.insert(source, (texels, group));
                if changed {
                    self.generation += 1;
                }
            }
            Some(_) | None => {
                if self.ghost_pictures.remove(&source).is_some() {
                    self.generation += 1;
                }
            }
        }
    }

    /// Zoom to the mouse, as of `at`, what scene `scene` (an index) and the
    /// scenes it shows draw of `sources` (every source zoomed now). Before
    /// [`DrawList::animate`], which can write the same records again. With
    /// nothing zoomed this does nothing.
    pub(crate) fn zoom(&mut self, scene: usize, at: Time, sources: &[Zooming]) {
        if sources.is_empty() {
            if std::mem::take(&mut self.zoomed) {
                self.zooms.clear();
                for index in 0..self.state.len() {
                    if self.state[index].zoom.take().is_some() {
                        self.rewrite(index);
                    }
                }
            }
            return;
        }
        self.zoomed = true;
        let compiled = self.compiled.clone();
        let nested = &compiled.list[scene].nested;
        for index in std::iter::once(scene).chain(nested.iter().map(|&n| n as usize)) {
            for draw in compiled.list[index].draws.clone() {
                let source = match compiled.draws[draw].sample {
                    Sample::Source(source) => source,
                    Sample::Temporal(temporal) => compiled.temporal[temporal as usize].source,
                    _ => continue,
                };
                let zoom = sources
                    .iter()
                    .find(|zooming| zooming.source == source)
                    .and_then(|zooming| {
                        let view = render::view(&self.placed(draw), self.state[draw].texels?)?;
                        let node = compiled.nodes[compiled.draws[draw].node].id;
                        let mut motion = self.zooms.remove(&node);
                        let zoom = zooming.step(&mut motion, at, view);
                        self.zooms.extend(motion.map(|motion| (node, motion)));
                        zoom
                    });
                if self.state[draw].zoom != zoom {
                    self.state[draw].zoom = zoom;
                    self.rewrite(draw);
                }
            }
        }
    }

    /// What the zoomed items of scene `scene` (an index) show, as last drawn.
    pub(crate) fn zoomed_items(&self, scene: usize) -> Vec<ZoomedItem> {
        fn walk(
            list: &DrawList,
            items: &[SceneItem],
            path: &mut String,
            node: &mut usize,
            out: &mut Vec<ZoomedItem>,
        ) {
            for (index, item) in items.iter().enumerate() {
                let parent = path.len();
                push_item_path(path, item, index);
                let mut draws = list.compiled.nodes[*node].draws.clone();
                // Nodes are in this order too: each item, then its children.
                *node += 1;
                let shows = draws.find_map(|draw| {
                    let draw = draw as usize;
                    render::zoomed_to(&list.placed(draw), list.state[draw].texels?)
                });
                out.extend(shows.map(|shows| ZoomedItem {
                    item: path[1..].to_string(),
                    shows,
                }));
                walk(list, &item.children, path, node, out);
                path.truncate(parent);
            }
        }
        let mut out = Vec::new();
        if self.zoomed {
            let items = &self.compiled.scenes[scene].items;
            let mut node = self.compiled.list[scene].nodes.start;
            walk(self, items, &mut String::new(), &mut node, &mut out);
        }
        out
    }

    /// Give the layers of scene `scene` (as [`crate::scene::layers`] made
    /// them) the zooms its draws have, for Move transitions.
    pub(crate) fn zoom_layers<'a, 'b>(
        &self,
        scene: usize,
        mut layers: impl Iterator<Item = &'b mut Layer<'a>>,
    ) where
        'a: 'b,
    {
        if !self.zoomed {
            return;
        }
        let list = &self.compiled.list[scene];
        let mut shown = vec![false; list.nodes.len()];
        for (offset, node) in self.compiled.nodes[list.nodes.clone()].iter().enumerate() {
            let parent = node.parent.is_none_or(|p| shown[p - list.nodes.start]);
            shown[offset] = parent && node.visible;
            if !shown[offset] {
                continue;
            }
            let Some(layer) = layers.next() else {
                return;
            };
            let mut draws = node.draws.clone();
            layer.zoom = draws.find_map(|draw| self.state[draw as usize].zoom);
        }
    }

    /// Evaluate the animations (`animations`, `animate_changes`, `enter`, and
    /// `exit`) of scene `scene` (an index) and of the scenes it shows at `at`,
    /// the scene having come on air at `on_air` and the engine's clock having
    /// started at `epoch`, and rewrite the records (and clips) they change.
    /// Returns whether any changed. With nothing animated this is an empty loop.
    pub(crate) fn animate(&mut self, scene: usize, at: Time, on_air: Time, epoch: Time) -> bool {
        // `next_tick` is skipped on reused still frames, so prune expired
        // bind groups here as well (at most once per `GROUP_AGE / 2`).
        if !self.groups.is_empty() {
            self.prune_groups_if_due(Instant::now());
        }
        let generation = self.generation;
        let compiled = self.compiled.clone();
        let nested = &compiled.list[scene].nested;
        for index in std::iter::once(scene).chain(nested.iter().map(|&n| n as usize)) {
            let list = &compiled.list[index];
            let has_motion = self.motion.has_work(&compiled, index);
            if list.touched.is_empty() && !has_motion {
                continue;
            }
            let scene_dynamic = self.motion.scene_dirty.get(index).copied().unwrap_or(false);
            if scene_dynamic {
                self.animate_scene_dynamic(&compiled, index, at, on_air, epoch);
            } else if !list.touched.is_empty() {
                let animations = &compiled.animations;
                for item in list.animated.clone() {
                    let animated = &animations.items[item];
                    let shown = animated
                        .shown
                        .and_then(|id| self.shown[id as usize].since)
                        .unwrap_or(at);
                    let clocks = Clocks {
                        on_air,
                        shown,
                        epoch,
                    };
                    animations.evaluate(item, at, &clocks, &mut self.values[item]);
                    self.animated += animated.tracks;
                }
                for touched in &animations.touched[list.touched.clone()] {
                    let node = touched.node as usize;
                    let moved = match touched.moved {
                        true => {
                            let (outer, fade) = match touched.parent {
                                0 => (touched.outer, 1.0),
                                parent => self.moved[parent as usize - 1],
                            };
                            let (place, own) = match touched.item.checked_sub(1) {
                                Some(item) => {
                                    let animated = &animations.items[item as usize];
                                    let values = &self.values[item as usize];
                                    let place = match animated.moves() {
                                        true => animated.place(values),
                                        false => touched.place,
                                    };
                                    (place, animated.opacity(values))
                                }
                                None => (touched.place, 1.0),
                            };
                            let moved = (outer.after(place), fade * own);
                            self.moved[node] = moved;
                            self.motion.world[node] = moved.0;
                            moved
                        }
                        // Only its style animates: where it is stays as compiled.
                        false => self.moved[node],
                    };
                    for draw in touched.draws.clone() {
                        match touched.styled {
                            true => self.rewrite(draw as usize),
                            false => self.reposition(draw as usize, moved),
                        }
                    }
                    if touched.clip > 0 {
                        self.rewrite_clip(node);
                    }
                }
            }
            if !self.motion.exits.is_empty() {
                self.animate_scene_exits(&compiled, index, at);
            }
        }
        // Expire finished exits in off-air scenes too so they stop pinning
        // `exit_content_textures`, `ghost_pictures`, and `exit_sources()`.
        // Bump `generation` once on removal so another feed sharing this list
        // (Studio Mode Preview) cannot reuse a frame with the expired ghost;
        // leave `scene_dirty`, `enters`, and `changes` intact.
        if !self.motion.exits.is_empty() {
            let before = self.motion.exits.len();
            self.motion.exits.retain(|exit| {
                let elapsed = at.as_nanos().saturating_sub(exit.began.as_nanos()).max(0);
                !exit.anim.is_finished(elapsed)
            });
            if self.motion.exits.len() != before {
                self.motion.exit_generation += 1;
                self.generation += 1;
                self.prune_exit_resources(&compiled);
            }
        }
        self.generation != generation
    }

    /// Evaluate a scene that has active `animate_changes` or `enter`
    /// animations (combining them with any `item.animations` and `apply_looks`).
    fn animate_scene_dynamic(
        &mut self,
        compiled: &CompiledScenes,
        scene_idx: usize,
        at: Time,
        on_air: Time,
        epoch: Time,
    ) {
        let list = &compiled.list[scene_idx];
        let animations = &compiled.animations;
        let mut any_still_active = false;
        let first_node = list.nodes.start;
        let mut effective_shown = vec![false; list.nodes.len()];
        for ni in list.nodes.clone() {
            let node = &compiled.nodes[ni];
            let mut snap = node.snapshot;
            if let Some(change) = self.motion.changes.get_mut(&node.id) {
                self.animated += change.active_tracks();
                let (live, active) = change.evaluate(&node.snapshot, at);
                snap = live;
                if active {
                    any_still_active = true;
                } else {
                    self.motion.changes.remove(&node.id);
                }
            }
            self.motion.live_snap[ni] = snap;

            let mut values = snap.base_values();
            let mut kf_props = 0u16;
            if let Some(item_idx) = node.animated.checked_sub(1) {
                let item_idx = item_idx as usize;
                let animated = &animations.items[item_idx];
                let shown = animated
                    .shown
                    .and_then(|id| self.shown[id as usize].since)
                    .unwrap_or(at);
                let clocks = Clocks {
                    on_air,
                    shown,
                    epoch,
                };
                AnimatedItem::evaluate_with_base(
                    animations,
                    item_idx,
                    &values,
                    at,
                    &clocks,
                    &mut self.values[item_idx],
                );
                values = self.values[item_idx];
                kf_props |= animated.props;
                self.animated += animated.tracks;
            }
            if let Some(enter) = self.motion.enters.get(&node.id) {
                let elapsed = at.as_nanos().saturating_sub(enter.began.as_nanos()).max(0);
                if enter.anim.is_finished(elapsed) {
                    self.motion.enters.remove(&node.id);
                } else {
                    any_still_active = true;
                    self.animated += enter.anim.track_count();
                    enter.anim.evaluate_elapsed(elapsed, &mut values);
                    kf_props |= enter.anim.props();
                }
            }
            let place = snap.place_with_keyframes(values[0], values[1], values[2], values[3]);
            let parent_world = node
                .parent
                .map_or(Affine::IDENTITY, |p| self.motion.world[p]);
            let world = parent_world.after(place);
            self.motion.world[ni] = world;
            let kf_opacity = values[4].clamp(0.0, 1.0);
            let parent_kf = node.parent.map_or(1.0, |p| self.moved[p].1);
            let parent_opacity = node.parent.map_or(1.0, |p| self.motion.opacity[p]);
            let look_opacity = self.node_look_opacity.get(ni).copied().unwrap_or(1.0);
            let eff_opacity =
                (parent_opacity * snap.opacity * kf_opacity * look_opacity).clamp(0.0, 1.0);
            self.motion.opacity[ni] = eff_opacity;
            self.moved[ni] = (world, parent_kf * kf_opacity);
            let parent_shown = node.parent.is_none_or(|p| {
                p.checked_sub(first_node)
                    .and_then(|i| effective_shown.get(i).copied())
                    .unwrap_or_else(|| self.motion.shown.get(p).copied().unwrap_or(true))
            });
            let node_shown = parent_shown
                && (node.visible || self.node_look_shown.get(ni).copied().unwrap_or(false));
            effective_shown[ni - first_node] = node_shown;

            for draw in node.draws.clone() {
                self.rewrite_dynamic(
                    draw as usize,
                    &snap,
                    world,
                    eff_opacity,
                    kf_props,
                    &values,
                    node_shown,
                );
            }
            if node.clip > 0 {
                self.rewrite_clip_dynamic(ni, world, &snap, kf_props, &values);
            }
        }
        if let Some(flag) = self.motion.scene_dirty.get_mut(scene_idx) {
            *flag = any_still_active;
        }
    }

    /// Evaluate and write records for active exiting items belonging to
    /// `scene_idx`. Removes finished exits and bumps generation.
    fn animate_scene_exits(&mut self, compiled: &CompiledScenes, scene_idx: usize, at: Time) {
        let scene = &compiled.list[scene_idx];
        let scene_id = scene.id.clone();
        let canvas_texels = Texels {
            width: compiled.canvas.0,
            height: compiled.canvas.1,
            kind: TexelKind::Premultiplied,
        };
        let mut i = 0;
        let mut removed = false;
        while i < self.motion.exits.len() {
            if self.motion.exits[i].scene_id != scene_id {
                i += 1;
                continue;
            }
            let parent_world = self.motion.exits[i]
                .parent_id
                .and_then(|pid| {
                    scene.nodes.clone().find(|&ni| {
                        compiled.nodes[ni].id == pid
                            && self.motion.shown.get(ni).copied().unwrap_or(false)
                    })
                })
                .map_or(self.motion.exits[i].outer, |pi| self.motion.world[pi]);
            let Some(kf_values) = self.motion.exits[i].evaluate(at, parent_world) else {
                self.motion.exits.remove(i);
                removed = true;
                continue;
            };
            self.animated += self.motion.exits[i].anim.track_count();
            let root_world = self.motion.exits[i].current_world;
            let root_opacity = self.motion.exits[i].current_opacity;
            let exit_anim = self.motion.exits[i].anim.clone();
            let draw_count = self.motion.exits[i].draws.len();
            for d in 0..draw_count {
                let (record_idx, placed, sample, shadow, base_margin, target, is_root) = {
                    let gd = &self.motion.exits[i].draws[d];
                    (
                        gd.record_index,
                        gd.placed,
                        gd.sample.clone(),
                        gd.shadow,
                        gd.margin,
                        gd.target,
                        gd.is_root,
                    )
                };
                let mut placed = placed;
                let rel_t = self.motion.exits[i].draws[d].rel_transform;
                let rel_o = self.motion.exits[i].draws[d].rel_opacity;
                placed.transform = root_world.after(rel_t);
                placed.opacity = (root_opacity * rel_o).clamp(0.0, 1.0);
                if is_root {
                    exit_anim.style(&kf_values, &mut placed);
                }
                let texels = if shadow {
                    None
                } else {
                    match &sample {
                        ExitingSample::Nothing => None,
                        ExitingSample::Source(id) => {
                            self.ghost_pictures.get(id).map(|(t, _)| *t).or_else(|| {
                                compiled.source_index(id).and_then(|s| {
                                    self.pictures[s as usize].as_ref().map(|(t, _)| *t)
                                })
                            })
                        }
                        ExitingSample::Scene(id) => {
                            compiled.scene_index(Some(id)).map(|_| canvas_texels)
                        }
                        ExitingSample::Content(key) => self
                            .exit_content_textures
                            .get(key)
                            .or_else(|| self.content_textures.get(key))
                            .map(|t| t.texels),
                    }
                };
                let mode = match (shadow, texels) {
                    (true, _) => Mode::Shadow,
                    (false, Some(_)) => Mode::Picture,
                    (false, None) => Mode::Fill,
                };
                let margin = if shadow {
                    placed.shadow_margin().unwrap_or(0.0).max(base_margin)
                } else {
                    base_margin
                };
                let record = render::record(&placed, texels, mode, target, margin);
                let shown = !faded(placed.opacity)
                    && placed.size[0] > 0.0
                    && placed.size[1] > 0.0
                    && (shadow || texels.is_some() || placed.fills())
                    && !(texels.is_some() && record.is_none());
                let prev_shown = self.motion.exits[i].draws[d].shown;
                self.motion.exits[i].draws[d].shown = shown;
                if shown != prev_shown {
                    self.generation += 1;
                }
                if let Some(record) = record
                    && record_idx < self.records.len()
                    && self.records[record_idx] != record
                {
                    self.records[record_idx] = record;
                    self.dirty = Some(match self.dirty {
                        Some((from, to)) => (from.min(record_idx), to.max(record_idx + 1)),
                        None => (record_idx, record_idx + 1),
                    });
                    self.generation += 1;
                }
            }
            i += 1;
        }
        if removed {
            self.motion.exit_generation += 1;
            self.generation += 1;
            self.prune_exit_resources(compiled);
        }
    }

    fn prune_exit_resources(&mut self, compiled: &CompiledScenes) {
        let exit_keys = self.motion.exit_content_keys();
        self.exit_content_textures
            .retain(|k, _| exit_keys.contains(k));
        let exit_sources = self.motion.exit_sources();
        self.ghost_pictures.retain(|id, _| {
            compiled.source_index(id).is_none() && exit_sources.iter().any(|s| s == id)
        });
    }

    /// Write draw `index`'s record using live `animate_changes` + keyframe values.
    #[allow(clippy::too_many_arguments)]
    fn rewrite_dynamic(
        &mut self,
        index: usize,
        snap: &ItemSnapshot,
        world: Affine,
        eff_opacity: f32,
        kf_props: u16,
        kf_values: &Values,
        node_shown: bool,
    ) {
        let draw = &self.compiled.draws[index];
        let state = self.state[index];
        let mut placed = draw.placed;
        snap.apply_to_placed(&mut placed);
        placed.transform = world;
        placed.opacity = eff_opacity;
        placed.shift = state.shift;
        placed.zoom = state.zoom;
        if kf_props != 0 {
            apply_style_props(kf_props, kf_values, &mut placed);
        }
        let mode = match (draw.shadow, state.texels) {
            (true, _) => Mode::Shadow,
            (false, Some(_)) => Mode::Picture,
            (false, None) => Mode::Fill,
        };
        let margin = if draw.shadow {
            placed.shadow_margin().unwrap_or(0.0).max(draw.margin)
        } else {
            draw.margin
        };
        let record = render::record(&placed, state.texels, mode, draw.target, margin);
        self.state[index].empty = record.is_none();
        let shown =
            node_shown && !faded(placed.opacity) && placed.size[0] > 0.0 && placed.size[1] > 0.0;
        if self.state[index].shown != shown {
            self.state[index].shown = shown;
            self.generation += 1;
        }
        let record = record.unwrap_or_else(|| {
            render::record(&placed, None, Mode::Fill, draw.target, margin)
                .expect("fills always draw")
        });
        if self.records[index] == record {
            return;
        }
        self.records[index] = record;
        self.dirty = Some(match self.dirty {
            Some((from, to)) => (from.min(index), to.max(index + 1)),
            None => (index, index + 1),
        });
        self.generation += 1;
    }

    fn rewrite_clip_dynamic(
        &mut self,
        index: usize,
        world: Affine,
        snap: &ItemSnapshot,
        kf_props: u16,
        kf_values: &Values,
    ) {
        let node = &self.compiled.nodes[index];
        let clip = node.clip as usize - 1;
        let old = self.clips[clip];
        let mut radius = snap.radius.map(|r| r.max(0.0));
        if kf_props & (1 << 7) != 0 {
            radius = std::array::from_fn(|i| kf_values[14 + i].max(0.0));
        }
        let own = LayerClip {
            transform: world,
            size: [snap.layout[2].max(0.0), snap.layout[3].max(0.0)],
            radius,
        };
        let record = render::clip_record(&own, old[2][2] as u32);
        if record != old {
            self.clips[clip] = record;
            self.clips_dirty = Some(match self.clips_dirty {
                Some((from, to)) => (from.min(clip), to.max(clip + 1)),
                None => (clip, clip + 1),
            });
            self.generation += 1;
        }
    }

    /// Write the clip node `index` makes as animations have moved it.
    fn rewrite_clip(&mut self, index: usize) {
        let node = &self.compiled.nodes[index];
        let clip = node.clip as usize - 1;
        let old = self.clips[clip];
        let radius = node.animated.checked_sub(1).and_then(|item| {
            let item = item as usize;
            self.compiled.animations.items[item].radius(&self.values[item])
        });
        let own = LayerClip {
            transform: self.moved[index].0,
            size: node.size,
            radius: radius.unwrap_or([0.0; 4]),
        };
        let mut record = render::clip_record(&own, old[2][2] as u32);
        if radius.is_none() {
            record[3] = old[3];
        }
        if record != old {
            self.clips[clip] = record;
            self.clips_dirty = Some(match self.clips_dirty {
                Some((from, to)) => (from.min(clip), to.max(clip + 1)),
                None => (clip, clip + 1),
            });
            self.generation += 1;
        }
    }

    /// Give `layers`, the layers [`crate::scene::layers`] makes of scene
    /// `scene` (an index; one per shown item, in order), the looks its
    /// animations last gave its items (for Move transitions).
    pub(crate) fn animate_layers<'a, 'b>(
        &self,
        scene: usize,
        layers: impl Iterator<Item = &'b mut Layer<'a>>,
    ) where
        'a: 'b,
    {
        let compiled = &self.compiled;
        let list = &compiled.list[scene];
        let has_dynamic = self.motion.scene_dirty.get(scene).copied().unwrap_or(false)
            || !self.motion.changes.is_empty()
            || !self.motion.enters.is_empty();
        if list.touched.is_empty() && !has_dynamic {
            return;
        }
        let first = list.nodes.start;
        let nodes = &compiled.nodes[list.nodes.clone()];
        let mut shown = vec![false; nodes.len()];
        let mut layers = layers;
        for (offset, node) in nodes.iter().enumerate() {
            let parent = node.parent.is_none_or(|parent| shown[parent - first]);
            shown[offset] = parent && node.visible;
            if !shown[offset] {
                continue;
            }
            let Some(layer) = layers.next() else {
                return;
            };
            let ni = first + offset;
            if has_dynamic {
                let snap = self.motion.live_snap[ni];
                layer.transform = self.motion.world[ni];
                layer.opacity = self.motion.opacity[ni];
                let mut placed = layer.placed();
                snap.apply_to_placed(&mut placed);
                if let Some(item) = node.animated.checked_sub(1) {
                    let item = item as usize;
                    compiled.animations.items[item].style(&self.values[item], &mut placed);
                }
                layer.size = placed.size;
                layer.background = placed.background;
                layer.border = placed.border;
                layer.radius = placed.radius;
                layer.shadow = placed.shadow;
                let [left, top, right, bottom] = placed.crop.map(|v| v.round().max(0.0) as u32);
                layer.crop = isocast_protocol::Crop {
                    left,
                    top,
                    right,
                    bottom,
                };
                continue;
            }
            if !node.touched {
                continue;
            }
            let (transform, opacity) = self.moved[ni];
            layer.transform = transform;
            layer.opacity *= opacity;
            if let Some(item) = node.animated.checked_sub(1) {
                let item = item as usize;
                let mut placed = layer.placed();
                compiled.animations.items[item].style(&self.values[item], &mut placed);
                layer.background = placed.background;
                layer.border = placed.border;
                layer.radius = placed.radius;
                layer.shadow = placed.shadow;
                let [left, top, right, bottom] = placed.crop.map(|v| v.round() as u32);
                layer.crop = isocast_protocol::Crop {
                    left,
                    top,
                    right,
                    bottom,
                };
            }
        }
    }

    /// The animated properties evaluated since this was last called.
    pub(crate) fn take_animated(&mut self) -> u32 {
        std::mem::take(&mut self.animated)
    }

    /// Counts changes to the records: a picture drawn at another
    /// generation would be drawn differently now.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Show `picture` (with `group`, the bind group that samples it) for
    /// source `source` (an index) from now on, or nothing.
    pub(crate) fn set_picture(
        &mut self,
        source: u32,
        picture: Option<(&GpuFrame, wgpu::BindGroup)>,
    ) {
        let source = source as usize;
        let Some((frame, group)) = picture else {
            if self.pictures[source].take().is_some() {
                for &index in &self.by_source[source] {
                    self.state[index].texels = None;
                    self.state[index].empty = false;
                }
                for (ti, item) in self.compiled.temporal.iter().enumerate() {
                    if item.source as usize == source
                        && matches!(self.temporal_pictures[ti], TemporalPicture::Unset)
                    {
                        for &index in &self.by_temporal[ti] {
                            self.state[index].texels = None;
                            self.state[index].empty = false;
                        }
                    }
                }
            }
            return;
        };
        let texels = frame.texels();
        if self.pictures[source]
            .as_ref()
            .is_none_or(|(was, _)| *was != texels)
        {
            for i in 0..self.by_source[source].len() {
                let index = self.by_source[source][i];
                if self.state[index].texels != Some(texels) {
                    self.state[index].texels = Some(texels);
                    self.rewrite(index);
                }
            }
        }
        // Update any temporal draws referencing this source that don't yet have
        // their own buffered frame (e.g. single-instant snapshots).
        for ti in 0..self.compiled.temporal.len() {
            if self.compiled.temporal[ti].source as usize == source
                && matches!(self.temporal_pictures[ti], TemporalPicture::Unset)
            {
                for i in 0..self.by_temporal[ti].len() {
                    let index = self.by_temporal[ti][i];
                    if self.state[index].texels != Some(texels) {
                        self.state[index].texels = Some(texels);
                        self.rewrite(index);
                    }
                }
            }
        }
        self.pictures[source] = Some((texels, group));
    }

    /// Show `picture` for per-item temporal draw `temporal` (an index in
    /// `CompiledScenes::temporal`), or blank/fill if `None` (so a compositor
    /// OOM or cleared temporal ring never silently leaks live frames; only
    /// callers that never call this method, such as single-instant snapshots,
    /// fall back to the live source).
    pub(crate) fn set_temporal_picture(
        &mut self,
        temporal: u32,
        picture: Option<(&GpuFrame, wgpu::BindGroup)>,
    ) {
        let temporal = temporal as usize;
        let Some((frame, group)) = picture else {
            let prev = std::mem::replace(
                &mut self.temporal_pictures[temporal],
                TemporalPicture::Blank,
            );
            if !matches!(prev, TemporalPicture::Blank) {
                let mut changed = matches!(prev, TemporalPicture::Bound(..));
                for i in 0..self.by_temporal[temporal].len() {
                    let index = self.by_temporal[temporal][i];
                    if self.state[index].texels.take().is_some() {
                        self.state[index].empty = false;
                        if self.compiled.draws[index].placed.fills() {
                            self.rewrite(index);
                        }
                        changed = true;
                    }
                }
                if changed {
                    self.generation += 1;
                }
            }
            return;
        };
        let texels = frame.texels();
        let same_texels = matches!(
            &self.temporal_pictures[temporal],
            TemporalPicture::Bound(was, _) if *was == texels
        );
        if !same_texels {
            for i in 0..self.by_temporal[temporal].len() {
                let index = self.by_temporal[temporal][i];
                if self.state[index].texels != Some(texels) {
                    self.state[index].texels = Some(texels);
                    self.rewrite(index);
                }
            }
        }
        self.temporal_pictures[temporal] = TemporalPicture::Bound(texels, group);
    }

    /// The bind group that samples `frame`, whose textures stay the same
    /// from frame to frame (see [`crate::gpu::FrameImporter::import_cached`]):
    /// made once, and kept while it is used.
    pub(crate) fn group(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        frame: &GpuFrame,
    ) -> wgpu::BindGroup {
        let now = Instant::now();
        self.prune_groups_if_due(now);
        self.group_seq = self.group_seq.wrapping_add(1);
        let seq = self.group_seq;
        let (plane0, plane1) = frame.planes();
        if let Some(cached) = self.groups.get_mut(plane0)
            && cached.plane1 == *plane1
        {
            cached.used = self.tick;
            cached.used_at = now;
            cached.seq = seq;
            return cached.group.clone();
        }
        if !self.groups.contains_key(plane0) && self.groups.len() >= MAX_GROUPS {
            self.prune_groups(now);
            while self.groups.len() >= MAX_GROUPS {
                let Some(oldest) = self
                    .groups
                    .iter()
                    .min_by_key(|(_, group)| (group.used_at, group.seq))
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                self.groups.remove(&oldest);
            }
        }
        let group = renderer.frame_group(gpu, frame);
        self.groups.insert(
            plane0.clone(),
            Group {
                plane1: plane1.clone(),
                group: group.clone(),
                used: self.tick,
                used_at: now,
                seq,
            },
        );
        group
    }

    /// A new frame begins: bind groups unused for a while are let go.
    pub(crate) fn next_tick(&mut self) {
        self.tick += 1;
        if self.groups.is_empty() {
            return;
        }
        let now = Instant::now();
        if self.tick.is_multiple_of(GROUP_TTL)
            || now.saturating_duration_since(self.groups_pruned) >= GROUP_AGE / 2
        {
            self.prune_groups(now);
        }
    }

    fn prune_groups(&mut self, now: Instant) {
        let tick = self.tick;
        self.groups.retain(|_, group| {
            tick.saturating_sub(group.used) <= GROUP_TTL
                && now.saturating_duration_since(group.used_at) < GROUP_AGE
        });
        self.groups_pruned = now;
    }

    fn prune_groups_if_due(&mut self, now: Instant) {
        if !self.groups.is_empty()
            && now.saturating_duration_since(self.groups_pruned) >= GROUP_AGE / 2
        {
            self.prune_groups(now);
        }
    }

    /// Apply the looks of items part of the way through a show or hide
    /// transition (by node id); with none, put back the looks of items
    /// that just finished one. Returns whether any record changed.
    pub(crate) fn apply_looks(&mut self, looks: &[(NodeId, ItemLook)]) -> bool {
        if looks.is_empty() && !self.looking {
            return false;
        }
        let generation = self.generation;
        let compiled = self.compiled.clone();
        let look = |id: NodeId| looks.iter().find(|(node, _)| *node == id).map(|(_, l)| *l);
        for (index, node) in compiled.nodes.iter().enumerate() {
            let look = look(node.id);
            self.node_look_opacity[index] = look.map_or(1.0, |look| look.opacity);
            self.node_look_shown[index] = look.is_some();
            let (opacity, shown) = node.parent.map_or((1.0, true), |parent| self.nodes[parent]);
            // As `crate::scene::layers_with` multiplies them.
            let opacity = opacity * node.opacity * look.map_or(1.0, |look| look.opacity);
            let shown = shown && (node.visible || look.is_some());
            self.nodes[index] = (opacity, shown);
        }
        for (index, draw) in compiled.draws.iter().enumerate() {
            let node = &compiled.nodes[draw.node];
            let (opacity, shown) = self.nodes[draw.node];
            let shift = look(node.id).map_or([0.0; 2], |look| {
                [look.shift[0] * node.size[0], look.shift[1] * node.size[1]]
            });
            let state = &mut self.state[index];
            let next_shown = shown && !faded(opacity);
            if state.shown != next_shown {
                state.shown = next_shown;
                self.generation += 1;
            }
            if state.opacity != opacity || state.shift != shift {
                state.opacity = opacity;
                state.shift = shift;
                self.rewrite(index);
            }
        }
        self.looking = !looks.is_empty();
        self.generation != generation
    }

    /// Write the transform and opacity animations give draw `index`'s item
    /// (`moved`) into its record: all an item that only moves or fades
    /// changes, and what
    /// [`DrawList::rewrite`] would write there (the rest of the record
    /// doesn't depend on them).
    fn reposition(&mut self, index: usize, (transform, opacity): (Affine, f32)) {
        let opacity = (self.state[index].opacity * opacity).clamp(0.0, 1.0);
        let [a, b, tx, c, d, ty] = transform.0;
        let record = &mut self.records[index];
        // Their fourth values place a click's ring, which stays.
        let rows = [[a, b, tx, record[0][3]], [c, d, ty, record[1][3]]];
        if record[0] == rows[0] && record[1] == rows[1] && record[8][0] == opacity {
            return;
        }
        record[0] = rows[0];
        record[1] = rows[1];
        record[8][0] = opacity;
        self.dirty = Some(match self.dirty {
            Some((from, to)) => (from.min(index), to.max(index + 1)),
            None => (index, index + 1),
        });
        self.generation += 1;
    }

    /// How draw `index` is placed by its look and animations.
    fn placed(&self, index: usize) -> render::Placed {
        let draw = &self.compiled.draws[index];
        let state = &self.state[index];
        let mut placed = draw.placed;
        placed.opacity = state.opacity;
        placed.shift = state.shift;
        let node = &self.compiled.nodes[draw.node];
        if node.touched {
            let (transform, opacity) = self.moved[draw.node];
            placed.transform = transform;
            placed.opacity *= opacity;
            if let Some(item) = node.animated.checked_sub(1) {
                let item = item as usize;
                self.compiled.animations.items[item].style(&self.values[item], &mut placed);
            }
        }
        placed.zoom = state.zoom;
        placed
    }

    /// Write draw `index`'s record for its picture, look and animations.
    fn rewrite(&mut self, index: usize) {
        let placed = self.placed(index);
        let draw = &self.compiled.draws[index];
        let state = self.state[index];
        let mode = match (draw.shadow, state.texels) {
            (true, _) => Mode::Shadow,
            (false, Some(_)) => Mode::Picture,
            (false, None) => Mode::Fill,
        };
        let record = render::record(&placed, state.texels, mode, draw.target, draw.margin);
        self.state[index].empty = record.is_none();
        // With nothing left of its picture it can still be filled.
        let record = record.unwrap_or_else(|| {
            render::record(&placed, None, Mode::Fill, draw.target, draw.margin)
                .expect("fills always draw")
        });
        if self.records[index] == record {
            return;
        }
        self.records[index] = record;
        self.dirty = Some(match self.dirty {
            Some((from, to)) => (from.min(index), to.max(index + 1)),
            None => (index, index + 1),
        });
        self.generation += 1;
    }

    /// Copy the records (and clips) changed since the last upload to the
    /// GPU, at the start of `encoder` (whose work draws them; it must be
    /// submitted).
    pub(crate) fn upload(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let clips = self.clips_dirty.take();
        let records = self.dirty.take();
        if clips.is_none() && records.is_none() {
            return;
        }
        if let Some((from, to)) = clips {
            record_bytes(&self.clips[from..to], &mut self.bytes);
            let offset = from as u64 * render::CLIP_BYTES;
            stage(
                &mut self.staging,
                encoder,
                &self.buffer.clips,
                offset,
                &self.bytes,
            );
        }
        if let Some((from, to)) = records {
            record_bytes(&self.records[from..to], &mut self.bytes);
            let offset = from as u64 * render::RECORD_BYTES;
            stage(
                &mut self.staging,
                encoder,
                &self.buffer.buffer,
                offset,
                &self.bytes,
            );
        }
        self.staging.finish_and_recall_on_submit(encoder);
    }

    /// Encode the program on black. A filtered scene is first drawn on
    /// transparent, exactly as it is when another scene samples it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        scene: usize,
        target: &wgpu::TextureView,
        filters: &mut Filters,
        at: Time,
    ) {
        if self.compiled.list[scene].filter_key.is_none() {
            self.encode_nested(gpu, renderer, encoder, scene, filters, at);
            self.draws += self.encode_one(renderer, encoder, scene, target, wgpu::Color::BLACK);
            return;
        }
        let Some(frame) = self.encode_canvas(gpu, renderer, encoder, scene, filters, at) else {
            self.draws += self.encode_one(renderer, encoder, scene, target, wgpu::Color::BLACK);
            return;
        };
        let target = target.texture();
        let size = (target.width(), target.height());
        let layer = Layer::full(&frame, size.0, size.1);
        renderer.encode(gpu, encoder, target, &[layer], size, wgpu::Color::BLACK);
        self.draws += 1;
    }

    pub(crate) fn set_raster_size(&mut self, size: (u32, u32)) {
        if self.raster_size != Some(size) {
            self.canvases.iter_mut().for_each(|canvas| *canvas = None);
            self.raster_size = Some(size);
        }
    }

    /// Encode drawing the scenes scene `scene` shows on their canvases,
    /// starting a new pass: only canvases drawn since show in it.
    pub(crate) fn encode_nested(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        scene: usize,
        filters: &mut Filters,
        at: Time,
    ) {
        self.pass += 1;
        for i in 0..self.compiled.list[scene].nested.len() {
            let nested = self.compiled.list[scene].nested[i] as usize;
            self.draw_canvas(gpu, renderer, encoder, nested, filters, at);
        }
    }

    /// The finished scene on transparent, including its nested scenes,
    /// for the program or a source mask (#115).
    pub(crate) fn encode_canvas(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        scene: usize,
        filters: &mut Filters,
        at: Time,
    ) -> Option<GpuFrame> {
        self.encode_nested(gpu, renderer, encoder, scene, filters, at);
        self.draw_canvas(gpu, renderer, encoder, scene, filters, at);
        self.canvas_frame(scene)
    }

    /// Draw one complete composite into its chain, keeping the last pass
    /// as the canvas sampled by every parent. No readback or resubmission.
    fn draw_canvas(
        &mut self,
        gpu: &Gpu,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        scene: usize,
        filters: &mut Filters,
        at: Time,
    ) {
        let mut draws = 0;
        let filtered = self.compiled.list[scene]
            .filter_key
            .as_deref()
            .and_then(|key| {
                filters.encode_chain(
                    gpu,
                    encoder,
                    key,
                    self.compiled.canvas,
                    &self.compiled.scenes[scene].filters,
                    at,
                    |encoder, texture| {
                        let view = texture.create_view(&Default::default());
                        draws = self.encode_one(
                            renderer,
                            encoder,
                            scene,
                            &view,
                            wgpu::Color::TRANSPARENT,
                        );
                    },
                )
            });
        let size = self.raster_size.unwrap_or(self.compiled.canvas);
        let canvas = &mut self.canvases[scene];
        if let Some(texture) = filtered {
            if canvas.as_ref().is_none_or(|c| c.view.texture() != &texture) {
                *canvas = Some(Canvas::new(gpu, renderer, &texture));
            }
        } else {
            if canvas.is_none() {
                match canvas_texture(gpu, renderer.format(), size) {
                    Ok(texture) => *canvas = Some(Canvas::new(gpu, renderer, &texture)),
                    Err(err) => {
                        isocast_diagnostics::diagnostic!(
                            "warn";
                            "isocastd: nested scene canvas {}×{} skipped: {err:#}",
                            size.0,
                            size.1
                        );
                        return;
                    }
                }
            }
            let view = &self.canvases[scene].as_ref().expect("made above").view;
            draws = self.encode_one(renderer, encoder, scene, view, wgpu::Color::TRANSPARENT);
        }
        self.draws += draws;
        self.drawn[scene] = self.pass;
    }

    /// The canvas scene `scene` (an index) was drawn on in this pass, as a
    /// picture for [`crate::scene::layers`].
    pub(crate) fn canvas_frame(&self, scene: usize) -> Option<GpuFrame> {
        (self.drawn[scene] == self.pass).then_some(())?;
        let texture = self.canvases[scene].as_ref()?.view.texture().clone();
        Some(GpuFrame {
            width: texture.width(),
            height: texture.height(),
            pixels: crate::gpu::GpuPixels::Premultiplied(texture),
        })
    }

    /// Encode one render pass drawing scene `scene` into `target`. Returns
    /// the draws made.
    fn encode_one(
        &self,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        scene: usize,
        target: &wgpu::TextureView,
        clear: wgpu::Color,
    ) -> u32 {
        let compiled = &self.compiled;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("scene"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        let range = compiled.list[scene].draws.clone();
        let scene_id = &compiled.list[scene].id;
        let has_exits = self.motion.exits.iter().any(|e| &e.scene_id == scene_id);
        if range.is_empty() && !has_exits {
            return 0;
        }
        pass.set_bind_group(0, &self.buffer.group, &[]);
        let blank = renderer.blank_group();
        let mut pipeline = None;
        let mut bound: Option<&wgpu::BindGroup> = None;
        let mut count = 0;
        let mut drawn_exits = if has_exits {
            vec![false; self.motion.exits.len()]
        } else {
            Vec::new()
        };
        let mut last_node = None;
        for index in range {
            let draw = &compiled.draws[index];
            if has_exits && last_node != Some(draw.node) {
                last_node = Some(draw.node);
                let node_id = compiled.nodes[draw.node].id;
                for (ei, exit) in self.motion.exits.iter().enumerate() {
                    if !drawn_exits[ei]
                        && &exit.scene_id == scene_id
                        && exit.next_sibling_id == Some(node_id)
                    {
                        drawn_exits[ei] = true;
                        for gd in &exit.draws {
                            self.emit_ghost_draw(
                                &mut pass,
                                renderer,
                                blank,
                                gd,
                                &mut pipeline,
                                &mut bound,
                                &mut count,
                            );
                        }
                    }
                }
            }
            let state = &self.state[index];
            if !state.shown {
                continue;
            }
            let (mode, group) = if draw.shadow {
                (Mode::Shadow, blank)
            } else {
                let picture = match draw.sample {
                    Sample::Source(source) => self.pictures[source as usize]
                        .as_ref()
                        .map(|(_, group)| group),
                    Sample::Scene(nested) => self.canvases[nested as usize]
                        .as_ref()
                        .filter(|_| self.drawn[nested as usize] == self.pass)
                        .map(|canvas| &canvas.group),
                    Sample::Content(content) => self.contents[content as usize]
                        .as_ref()
                        .map(|texture| &texture.group),
                    Sample::Temporal(temporal) => {
                        match &self.temporal_pictures[temporal as usize] {
                            TemporalPicture::Bound(_, group) => Some(group),
                            TemporalPicture::Blank => None,
                            TemporalPicture::Unset => {
                                let source = compiled.temporal[temporal as usize].source as usize;
                                self.pictures[source].as_ref().map(|(_, group)| group)
                            }
                        }
                    }
                    Sample::Nothing => None,
                };
                match picture {
                    // Its crop leaves nothing to draw.
                    Some(_) if state.empty => continue,
                    Some(group) => (Mode::Picture, group),
                    None if draw.placed.fills() => (Mode::Fill, blank),
                    None => continue,
                }
            };
            let blend = draw.placed.blend;
            if pipeline != Some((mode, blend)) {
                pass.set_pipeline(renderer.pipeline(mode, blend));
                pipeline = Some((mode, blend));
            }
            if bound.is_none_or(|bound| bound != group) {
                pass.set_bind_group(1, group, &[]);
                bound = Some(group);
            }
            let record = index as u32;
            pass.draw(0..4, record..record + 1);
            count += 1;
        }
        if has_exits {
            for (ei, exit) in self.motion.exits.iter().enumerate() {
                if !drawn_exits[ei] && &exit.scene_id == scene_id {
                    for gd in &exit.draws {
                        self.emit_ghost_draw(
                            &mut pass,
                            renderer,
                            blank,
                            gd,
                            &mut pipeline,
                            &mut bound,
                            &mut count,
                        );
                    }
                }
            }
        }
        count
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ghost_draw<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        renderer: &'a Renderer,
        blank: &'a wgpu::BindGroup,
        gd: &ExitingDraw,
        pipeline: &mut Option<(Mode, isocast_protocol::Blend)>,
        bound: &mut Option<&'a wgpu::BindGroup>,
        count: &mut u32,
    ) {
        if !gd.shown {
            return;
        }
        let compiled = &self.compiled;
        let (mode, group) = if gd.shadow {
            (Mode::Shadow, blank)
        } else {
            let picture = match &gd.sample {
                ExitingSample::Source(id) => {
                    self.ghost_pictures.get(id).map(|(_, g)| g).or_else(|| {
                        compiled
                            .source_index(id)
                            .and_then(|s| self.pictures[s as usize].as_ref().map(|(_, g)| g))
                    })
                }
                ExitingSample::Scene(id) => compiled.scene_index(Some(id)).and_then(|nested| {
                    self.canvases[nested]
                        .as_ref()
                        .filter(|_| self.drawn[nested] == self.pass)
                        .map(|canvas| &canvas.group)
                }),
                ExitingSample::Content(key) => self
                    .exit_content_textures
                    .get(key)
                    .or_else(|| self.content_textures.get(key))
                    .map(|t| &t.group),
                ExitingSample::Nothing => None,
            };
            match picture {
                Some(group) => (Mode::Picture, group),
                None if gd.placed.fills() => (Mode::Fill, blank),
                None => return,
            }
        };
        let blend = gd.placed.blend;
        if *pipeline != Some((mode, blend)) {
            pass.set_pipeline(renderer.pipeline(mode, blend));
            *pipeline = Some((mode, blend));
        }
        if bound.is_none_or(|b| b != group) {
            pass.set_bind_group(1, group, &[]);
            *bound = Some(group);
        }
        let record = gd.record_index as u32;
        pass.draw(0..4, record..record + 1);
        *count += 1;
    }

    /// The draws encoded since this was last called.
    pub(crate) fn take_draws(&mut self) -> u32 {
        std::mem::take(&mut self.draws)
    }
}

/// `picture` (straight-alpha RGBA) as a texture, sampled as a captured
/// BGRA frame is (the same texels, so content draws as the same picture
/// shown by a source would).
fn content_texture(
    gpu: &Gpu,
    renderer: &Renderer,
    picture: &Picture,
) -> anyhow::Result<ContentTexture> {
    let size = wgpu::Extent3d {
        width: picture.width,
        height: picture.height,
        depth_or_array_layers: 1,
    };
    let texture = gpu.create_texture_checked(&wgpu::TextureDescriptor {
        label: Some("content"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })?;
    write_picture(gpu, &texture, picture);
    let group = renderer.planes_group(gpu, &texture, &texture);
    Ok(ContentTexture {
        texels: Texels {
            width: picture.width,
            height: picture.height,
            kind: TexelKind::Rgb,
        },
        texture,
        group,
    })
}

/// Write `picture` into `texture`, a content texture its size (queued
/// before the next frame's work, which is the first to draw it).
fn write_picture(gpu: &Gpu, texture: &wgpu::Texture, picture: &Picture) {
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &picture.rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(picture.width * 4),
            rows_per_image: Some(picture.height),
        },
        wgpu::Extent3d {
            width: picture.width,
            height: picture.height,
            depth_or_array_layers: 1,
        },
    );
}

/// Copy `bytes` into `target` at `offset` through `staging`, in `encoder`.
fn stage(
    staging: &mut wgpu::util::StagingBelt,
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::Buffer,
    offset: u64,
    bytes: &[u8],
) {
    let Some(size) = wgpu::BufferSize::new(bytes.len() as u64) else {
        return;
    };
    staging
        .write_buffer(encoder, target, offset, size)
        .copy_from_slice(bytes);
}

/// Whether an `opacity` draws nothing (as [`render::Placed::is_empty`] has
/// it).
fn faded(opacity: f32) -> bool {
    opacity <= 0.0
}
