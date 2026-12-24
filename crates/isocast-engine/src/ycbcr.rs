//! Converting a drawn picture to 8-bit or 10-bit 4:2:0 Y'CbCr on the GPU via
//! render passes (never compute shaders, which allocate an extra GPU compute
//! context), which is what the encoders take: they then don't convert each
//! frame themselves, and an 8-bit frame is 1.5 bytes a pixel (3 for 10-bit
//! `x420` / P010) instead of BGRA's 4.

use std::sync::{Arc, OnceLock};

use crate::gpu::Gpu;

/// Rec. 709 in video range, the way the files are tagged: Y' from 16 to 235
/// and Cb, Cr from 16 to 240 (8-bit codes); chroma is the average of each
/// 2×2 block of pixels.
const SHADER: &str = r#"
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;

struct Varyings {
    @builtin(position) position: vec4<f32>,
}

// One triangle that covers the target.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> Varyings {
    let corner = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: Varyings;
    out.position = vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

const KR: f32 = 0.2126;
const KB: f32 = 0.0722;

fn luma(rgb: vec3<f32>) -> f32 {
    return dot(rgb, vec3<f32>(KR, 1.0 - KR - KB, KB));
}

fn texel(at: vec2<i32>) -> vec3<f32> {
    let last = vec2<i32>(textureDimensions(picture)) - vec2<i32>(1);
    let rgb = textureLoad(picture, clamp(at, vec2<i32>(0), last), 0).rgb;
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_luma(in: Varyings) -> @location(0) vec4<f32> {
    let y = luma(texel(vec2<i32>(in.position.xy)));
    return vec4<f32>((16.0 + 219.0 * y) / 255.0, 0.0, 0.0, 1.0);
}

@fragment
fn fs_chroma(in: Varyings) -> @location(0) vec4<f32> {
    // `in.position.xy` is `(cx + 0.5, cy + 0.5)`, so doubling lands on the
    // exact centre of the 2×2 block `(2*cx + 1, 2*cy + 1)`; ClampToEdge
    // matches edge-clamped 2×2 averaging on odd dimensions too.
    let uv = (in.position.xy * 2.0) / vec2<f32>(textureDimensions(picture));
    let rgb = clamp(
        textureSampleLevel(picture, smp, uv, 0.0).rgb,
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    let y = luma(rgb);
    let cb = (rgb.b - y) / (2.0 * (1.0 - KB));
    let cr = (rgb.r - y) / (2.0 * (1.0 - KR));
    return vec4<f32>((vec2<f32>(128.0) + 224.0 * vec2<f32>(cb, cr)) / 255.0, 0.0, 1.0);
}
"#;

/// 10-bit Rec. 709 in video range (Y' in 64..=940, Cb/Cr in 64..=960), packed
/// into the high 10 bits of 16-bit UNORM (`code << 6`) for `x420` / P010.
/// Kept in a separate module compiled lazily on first 10-bit use so 8-bit
/// pipelines stay untouched and pay zero startup cost.
const SHADER_10: &str = r#"
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;

struct Varyings {
    @builtin(position) position: vec4<f32>,
}

// One triangle that covers the target.
@vertex
fn vs(@builtin(vertex_index) i: u32) -> Varyings {
    let corner = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: Varyings;
    out.position = vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

const KR: f32 = 0.2126;
const KB: f32 = 0.0722;

fn luma(rgb: vec3<f32>) -> f32 {
    return dot(rgb, vec3<f32>(KR, 1.0 - KR - KB, KB));
}

fn texel(at: vec2<i32>) -> vec3<f32> {
    let last = vec2<i32>(textureDimensions(picture)) - vec2<i32>(1);
    let rgb = textureLoad(picture, clamp(at, vec2<i32>(0), last), 0).rgb;
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_luma_10(in: Varyings) -> @location(0) vec4<f32> {
    let y = luma(texel(vec2<i32>(in.position.xy)));
    let code = clamp(round(64.0 + 876.0 * y), 64.0, 940.0);
    return vec4<f32>((code * 64.0) / 65535.0, 0.0, 0.0, 1.0);
}

@fragment
fn fs_chroma_10(in: Varyings) -> @location(0) vec4<f32> {
    let uv = (in.position.xy * 2.0) / vec2<f32>(textureDimensions(picture));
    let rgb = clamp(
        textureSampleLevel(picture, smp, uv, 0.0).rgb,
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    let y = luma(rgb);
    let cb = (rgb.b - y) / (2.0 * (1.0 - KB));
    let cr = (rgb.r - y) / (2.0 * (1.0 - KR));
    let code = clamp(
        round(vec2<f32>(512.0) + 896.0 * vec2<f32>(cb, cr)),
        vec2<f32>(64.0),
        vec2<f32>(960.0),
    );
    return vec4<f32>((code * 64.0) / 65535.0, 0.0, 1.0);
}
"#;

#[derive(Clone)]
struct Planes {
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
}

/// The passes that convert a picture into a frame's Y'CbCr planes.
#[derive(Clone)]
pub struct ToYCbCr {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    eight_bit: Planes,
    /// Built lazily on the first 10-bit encode and shared across every clone
    /// of this [`Gpu`]'s `ToYCbCr`.
    ten_bit: Arc<OnceLock<Planes>>,
}

impl ToYCbCr {
    pub fn new(gpu: &Gpu) -> Self {
        if let Some(cached) = gpu.to_ycbcr.get() {
            return cached.clone();
        }
        #[cfg(windows)]
        let _build = gpu.pipeline_build_guard();
        gpu.to_ycbcr.get_or_init(|| Self::build(gpu)).clone()
    }

    fn build(gpu: &Gpu) -> Self {
        let device = &gpu.device;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("to ycbcr"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("to ycbcr"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let eight_bit = build_planes(
            device,
            &layout,
            "to ycbcr",
            SHADER,
            ("fs_luma", wgpu::TextureFormat::R8Unorm),
            ("fs_chroma", wgpu::TextureFormat::Rg8Unorm),
        );
        Self {
            layout,
            sampler,
            eight_bit,
            ten_bit: Arc::default(),
        }
    }

    fn ten_bit_planes(&self, gpu: &Gpu) -> &Planes {
        if let Some(planes) = self.ten_bit.get() {
            return planes;
        }
        #[cfg(windows)]
        let _build = gpu.pipeline_build_guard();
        self.ten_bit.get_or_init(|| {
            build_planes(
                &gpu.device,
                &self.layout,
                "to ycbcr 10-bit",
                SHADER_10,
                ("fs_luma_10", wgpu::TextureFormat::R16Unorm),
                ("fs_chroma_10", wgpu::TextureFormat::Rg16Unorm),
            )
        })
    }

    /// Pre-build the 10-bit `R16Unorm` / `Rg16Unorm` render pipelines before
    /// a 10-bit recording starts. Requires [`Gpu::supports_ycbcr_10bit`].
    pub fn warm_10bit(&self, gpu: &Gpu) {
        debug_assert!(gpu.supports_ycbcr_10bit());
        let _ = self.ten_bit_planes(gpu);
    }

    /// What the passes read: `picture`, an opaque RGB texture (any channel
    /// order its format names). Made once per picture texture.
    pub fn bind(&self, gpu: &Gpu, picture: &wgpu::Texture) -> wgpu::BindGroup {
        let view = picture.create_view(&Default::default());
        gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("to ycbcr"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }

    /// Encode converting the picture `bound` names into a frame's `luma`
    /// (an `R8Unorm` view, the picture's size) and `chroma` (`Rg8Unorm`,
    /// half its size) planes.
    pub fn encode(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bound: &wgpu::BindGroup,
        luma: &wgpu::TextureView,
        chroma: &wgpu::TextureView,
    ) {
        encode_planes(&self.eight_bit, encoder, bound, luma, chroma);
    }

    /// Encode converting the picture `bound` names into a 10-bit frame's
    /// `luma` (`R16Unorm`, the picture's size) and `chroma` (`Rg16Unorm`,
    /// half its size) planes, MSB-aligned (`code << 6`). Builds the 10-bit
    /// render pipelines lazily on first use. Requires
    /// [`Gpu::supports_ycbcr_10bit`].
    pub fn encode_10bit(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        bound: &wgpu::BindGroup,
        luma: &wgpu::TextureView,
        chroma: &wgpu::TextureView,
    ) {
        debug_assert!(gpu.supports_ycbcr_10bit());
        encode_planes(self.ten_bit_planes(gpu), encoder, bound, luma, chroma);
    }
}

fn build_planes(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    label: &str,
    source: &str,
    luma: (&str, wgpu::TextureFormat),
    chroma: (&str, wgpu::TextureFormat),
) -> Planes {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        ..Default::default()
    });
    let pipeline = |(entry, format): (&str, wgpu::TextureFormat)| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(entry),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        })
    };
    Planes {
        luma: pipeline(luma),
        chroma: pipeline(chroma),
    }
}

fn encode_planes(
    planes: &Planes,
    encoder: &mut wgpu::CommandEncoder,
    bound: &wgpu::BindGroup,
    luma: &wgpu::TextureView,
    chroma: &wgpu::TextureView,
) {
    for (view, pipeline) in [(luma, &planes.luma), (chroma, &planes.chroma)] {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("to ycbcr"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    // Every texel is written; clearing costs nothing on
                    // tile-based GPUs, unlike loading.
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bound, &[]);
        pass.draw(0..3, 0..1);
    }
}
