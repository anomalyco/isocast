//! A pipeline per attachment format and one immutable placement per visible
//! ring and geometry. Bindings cache texture views, never the slot's lease.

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
    #[cfg(windows)]
    registration_error: Option<String>,
}

impl Video {
    pub(super) fn visible(&self) -> bool {
        self.pipelines.values().any(|p| !p.pictures.is_empty())
    }

    pub(super) fn release(&mut self) {
        self.pipelines.clear();
    }

    /// Returns false when Rune can use its default UI path.
    pub(super) fn render(&mut self, frame: &mut rune::Frame<'_, crate::App>) -> bool {
        let device = frame.device;
        let key = frame.device_key();
        if self.device.is_some_and(|previous| previous != key) {
            // A host can also move to a new device without a loss callback.
            self.release();
        } else if self.device.is_none() {
            self.device = Some(key);
            // Also cover a Rune-owned device if the startup adapter was
            // unavailable. SharedFrame::texture checks the allocation LUID.
            #[cfg(windows)]
            {
                self.registration_error = isocast_client::shared::register_gpu(device, frame.queue)
                    .err()
                    .map(|e| format!("{e:#}"));
            }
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
        frame
            .ui
            .draw_with(frame.encoder, frame.target, clear, &mut |pass, site| {
                let Some(source) = feeds.gpu_frame(site.mark) else {
                    return;
                };
                // A replacement device may reuse wgpu ids. The client's cached
                // slot textures and Windows release queue belong to the original.
                if self.device != Some(key) {
                    feeds.gpu_error(site.mark, "The preview GPU changed".into());
                    return;
                }
                #[cfg(windows)]
                if let Some(error) = &self.registration_error {
                    feeds.gpu_error(site.mark, error.clone());
                    return;
                }
                let pipeline = self
                    .pipelines
                    .entry(site.format)
                    .or_insert_with(|| Pipeline::new(device, site.format));
                if let Err(error) = pipeline.draw(device, pass, site, source) {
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
    pictures: HashMap<(u64, Placement), Picture>,
}

struct Picture {
    placement: wgpu::Buffer,
    slots: HashMap<u32, wgpu::BindGroup>,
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
        pass: &mut wgpu::RenderPass<'_>,
        site: &EffectSite<'_>,
        frame: Arc<SharedFrame>,
    ) -> anyhow::Result<()> {
        let [_, _, width, height] = site.instance.rect;
        if width <= 0.0 || height <= 0.0 || site.opacity <= 0.0 {
            return Ok(());
        }
        let (ring, slot) = frame.cache_key();
        let placement = placement(site);
        let picture = self.pictures.entry((ring, placement)).or_insert_with(|| {
            let bytes = placement.map(|row| row.map(u32::to_ne_bytes));
            Picture {
                placement: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("Isocast preview placement"),
                    contents: bytes.as_flattened().as_flattened(),
                    usage: wgpu::BufferUsages::UNIFORM,
                }),
                slots: HashMap::new(),
                visible: false,
            }
        });
        let group = match picture.slots.entry(slot) {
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
                            resource: picture.placement.as_entire_binding(),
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
        pass.on_submitted_work_done(move || drop(frame));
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
