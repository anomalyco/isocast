//! A pipeline per attachment format and one reusable placement uniform buffer
//! per visible mark site. Bindings cache texture views per `(ring, slot)`,
//! never the slot's lease.

use std::collections::{HashMap, hash_map::Entry};
use std::sync::Arc;

use isocast_client::shared::SharedFrame;
use rune::compose::DeviceKey;
use rune::render::{CLIP_WGSL, EffectSite};
use rune::wgpu::{self, util::DeviceExt};

#[derive(Default)]
pub(super) struct Video {
    device: Option<DeviceKey>,
    pipelines: HashMap<wgpu::TextureFormat, Pipeline>,
    registration_error: Option<String>,
    reset_feeds: bool,
}

impl Video {
    pub(super) fn visible(&self) -> bool {
        self.pipelines.values().any(|p| !p.pictures.is_empty())
    }

    pub(super) fn release(&mut self) {
        self.pipelines.clear();
        if self.device.take().is_some() {
            self.reset_feeds = true;
        }
        self.registration_error = None;
        isocast_client::shared::release_gpu();
    }

    /// Returns false when Rune can use its default UI path.
    pub(super) fn render(&mut self, frame: &mut rune::Frame<'_, crate::App>) -> bool {
        let device = frame.device;
        let queue = frame.queue;
        let key = frame.device_key();
        if self.device.is_some_and(|previous| previous != key) {
            // A host can also move to a new device without a loss callback.
            self.release();
        }
        if self.device.is_none() {
            self.device = Some(key);
            // Also cover a Rune-owned or post-TDR replacement device.
            // SharedFrame::texture checks the allocation LUID and queue.
            self.registration_error = isocast_client::shared::register_gpu(device, queue)
                .err()
                .map(|e| format!("{e:#}"));
        }
        if std::mem::take(&mut self.reset_feeds) {
            frame.rt.state.feeds.restart_shared();
        }

        if frame.effect_slots().next().is_none() {
            for pipeline in self.pipelines.values_mut() {
                pipeline.pictures.clear();
            }
            return false;
        }

        let clear = frame.rt.clear_color();
        frame.prepare_ui();
        let feeds = &frame.rt.state.feeds;
        // A multiview can show one mark in more than one place; give each
        // occurrence its own uniform buffer so `write_buffer` never collides.
        let mut seen: Vec<(u32, u32)> = Vec::new();
        frame
            .ui
            .draw_with(frame.encoder, frame.target, clear, &mut |pass, site| {
                let Some(source) = feeds.gpu_frame(site.mark) else {
                    return;
                };
                if let Some(error) = &self.registration_error {
                    feeds.gpu_error(site.mark, error.clone());
                    return;
                }
                let occurrence = match seen.iter_mut().find(|(mark, _)| *mark == site.mark) {
                    Some((_, count)) => {
                        let at = *count;
                        *count += 1;
                        at
                    }
                    None => {
                        seen.push((site.mark, 1));
                        0
                    }
                };
                let pipeline = self
                    .pipelines
                    .entry(site.format)
                    .or_insert_with(|| Pipeline::new(device, site.format));
                if let Err(error) = pipeline.draw(device, queue, pass, site, occurrence, source) {
                    feeds.gpu_error(site.mark, format!("{error:#}"));
                }
            });
        for pipeline in self.pipelines.values_mut() {
            pipeline
                .pictures
                .retain(|_, p| std::mem::take(&mut p.visible));
        }
        true
    }
}

struct Pipeline {
    render: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    pictures: HashMap<(u32, u32), Picture>,
}

struct Picture {
    buffer: wgpu::Buffer,
    placement: Placement,
    ring: u64,
    slots: HashMap<(u64, u32), wgpu::BindGroup>,
    visible: bool,
}

impl Pipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Isocast preview"),
            source: wgpu::ShaderSource::Wgsl(
                format!("{CLIP_WGSL}\n{}", include_str!("preview.wgsl")).into(),
            ),
        });
        let render = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Isocast preview"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            render,
            sampler,
            pictures: HashMap::new(),
        }
    }

    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'_>,
        site: &EffectSite<'_>,
        occurrence: u32,
        frame: Arc<SharedFrame>,
    ) -> anyhow::Result<()> {
        let [_, _, width, height] = site.instance.rect;
        if width <= 0.0 || height <= 0.0 || site.opacity <= 0.0 {
            crate::preview::release_later(frame);
            return Ok(());
        }
        let (ring, slot) = frame.cache_key();
        let placement = placement(site);
        let picture = match self.pictures.entry((site.mark, occurrence)) {
            Entry::Occupied(entry) => {
                let picture = entry.into_mut();
                if picture.placement != placement {
                    let bytes = placement.map(|row| row.map(u32::to_ne_bytes));
                    queue.write_buffer(&picture.buffer, 0, bytes.as_flattened().as_flattened());
                    picture.placement = placement;
                }
                if picture.ring != ring {
                    picture.slots.clear();
                    picture.ring = ring;
                }
                picture
            }
            Entry::Vacant(entry) => {
                let bytes = placement.map(|row| row.map(u32::to_ne_bytes));
                entry.insert(Picture {
                    buffer: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("Isocast preview placement"),
                        contents: bytes.as_flattened().as_flattened(),
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    }),
                    placement,
                    ring,
                    slots: HashMap::new(),
                    visible: false,
                })
            }
        };
        let group = match picture.slots.entry((ring, slot)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let texture = frame.texture(device)?;
                let view = texture.create_view(&Default::default());
                entry.insert(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Isocast shared preview"),
                    layout: &self.render.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: picture.buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                }))
            }
        };
        picture.visible = true;
        pass.set_pipeline(&self.render);
        pass.set_bind_group(0, &*group, &[]);
        pass.draw(0..4, 0..1);
        // Rune submits after this hook. A queue callback here would fence the
        // *previous* submit; a pass callback travels with these exact reads.
        // On Windows SharedFrame's final drop also signals the DX12 fence.
        pass.on_submitted_work_done(move || crate::preview::release_later(frame));
        Ok(())
    }
}

// Same 16-byte rows as Placement in the shader. Preserve Rune's packed
// clipping words verbatim, including binary16 widths and mixed corner radii.
type Placement = [[u32; 4]; 5];

fn placement(site: &EffectSite<'_>) -> Placement {
    let [x, y] = site.origin;
    let [w, h] = site.size;
    let [lo, hi] = site.fade_stops;
    [
        site.instance.rect.map(f32::to_bits),
        [x, y, w as f32, h as f32].map(f32::to_bits),
        site.instance.clip.map(f32::to_bits),
        site.instance.fade,
        [
            lo,
            hi,
            site.opacity,
            if site.srgb_blend { 1.0 } else { 0.0 },
        ]
        .map(f32::to_bits),
    ]
}
