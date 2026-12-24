//! Scene transitions on the GPU. The program draws the scene it changes
//! from and the one it changes to on canvases of their own, then one
//! full-screen pass here combines them by the transition's progress: a
//! fade, a swipe or slide (the scenes shifted), a fade through a colour, a
//! luma wipe (a pattern's brightness says where the next scene shows
//! first), or a stinger (a video over the switch, with an optional matte).
//! Move is different: it draws the items themselves on their way, so it
//! works on the scenes' layers ([`moved`]).

use std::collections::HashMap;

use isocast_protocol::{
    Align, Blend, Crop, Direction, Easing, Fit, Keyframes, LumaPattern, ScaleFilter, Scene,
    SceneItem, Swipe, TransitionKind,
};
use wgpu::util::DeviceExt;

use crate::animate::CompiledAnim;
use crate::gpu::{Gpu, GpuFrame};
use crate::render::{Affine, Layer, LayerClip, LayerShadow};
use crate::scene::canvas_texture;
use crate::shader::{ShaderCache, ShaderGlobals, ShaderKind};

/// How many vec4 parameters a pass gets.
const PARAMS: usize = 4;

const SHADER: &str = r#"
struct Params {
    v: array<vec4<f32>, 4>,
}

// The scene changed from and the one changed to, drawn on canvases.
@group(0) @binding(0) var before: texture_2d<f32>;
@group(0) @binding(1) var after: texture_2d<f32>;
// A luma wipe's picture, or a stinger's matte (drawn on a canvas).
@group(0) @binding(2) var pattern: texture_2d<f32>;
// A stinger's picture, premultiplied.
@group(0) @binding(3) var overlay: texture_2d<f32>;
@group(0) @binding(4) var smp: sampler;
@group(0) @binding(5) var<uniform> params: Params;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

// One triangle covering the target.
@vertex
fn vs(@builtin(vertex_index) index: u32) -> Varyings {
    let xy = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: Varyings;
    out.position = vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x, 1.0 - xy.y);
    return out;
}

const LUMA: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);
const TAU: f32 = 6.28318530718;

// v0.x: progress.
@fragment
fn fade(in: Varyings) -> @location(0) vec4<f32> {
    let a = textureSampleLevel(before, smp, in.uv, 0.0);
    let b = textureSampleLevel(after, smp, in.uv, 0.0);
    return mix(a, b, params.v[0].x);
}

// The scene changed from (`which` 0) or to (1), moved by `offset` (in
// canvas widths and heights), at `uv`; transparent where it isn't.
fn shifted(uv: vec2<f32>, offset: vec2<f32>, which: u32) -> vec4<f32> {
    let at = uv - offset;
    let inside = all(at >= vec2<f32>(0.0)) && all(at <= vec2<f32>(1.0));
    var c: vec4<f32>;
    if (which == 0u) {
        c = textureSampleLevel(before, smp, clamp(at, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
    } else {
        c = textureSampleLevel(after, smp, clamp(at, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
    }
    return select(vec4<f32>(0.0), c, inside);
}

// v0.xy: where the scene changed from is moved to, v0.zw: where the next
// is; v1.x: 1 if the next is drawn on top. Where neither is: black.
@fragment
fn shift(in: Varyings) -> @location(0) vec4<f32> {
    let a = shifted(in.uv, params.v[0].xy, 0u);
    let b = shifted(in.uv, params.v[0].zw, 1u);
    let next_on_top = params.v[1].x > 0.5;
    let top = select(a, b, next_on_top);
    let bottom = select(b, a, next_on_top);
    let under = select(vec4<f32>(0.0, 0.0, 0.0, 1.0), bottom, bottom.a > 0.0);
    return top + under * (1.0 - top.a);
}

// v0.x: progress, v0.y: switch point (0 to 1); v1.rgb: the colour.
@fragment
fn fade_to_color(in: Varyings) -> @location(0) vec4<f32> {
    let p = params.v[0].x;
    let switch_at = params.v[0].y;
    let color = vec4<f32>(params.v[1].rgb, 1.0);
    if (p < switch_at) {
        return mix(textureSampleLevel(before, smp, in.uv, 0.0), color, p / switch_at);
    }
    let rest = max(1.0 - switch_at, 1e-6);
    return mix(color, textureSampleLevel(after, smp, in.uv, 0.0), clamp((p - switch_at) / rest, 0.0, 1.0));
}

// A built-in pattern's brightness at `uv` on a canvas of `size`.
fn built_in(kind: i32, uv: vec2<f32>, size: vec2<f32>) -> f32 {
    let d = abs(uv - 0.5);
    switch kind {
        case 0: { return uv.x; }
        case 1: { return uv.y; }
        case 2: { return (uv.x + uv.y) * 0.5; }
        case 3: { return d.x * 2.0; }
        case 4: { return d.y * 2.0; }
        case 5: { return max(d.x, d.y) * 2.0; }
        case 6: { return length((uv - 0.5) * size) / length(size * 0.5); }
        case 7: { return d.x + d.y; }
        case 8: {
            let p = (uv - 0.5) * size;
            // Clockwise from twelve o'clock (y points down).
            return fract(atan2(p.x, -p.y) / TAU + 1.0);
        }
        case 9: { return fract(uv.y * 8.0); }
        case 10: { return fract(uv.x * 8.0); }
        default: {
            let cells = vec2<f32>(8.0, max(round(8.0 * size.y / size.x), 1.0));
            let cell = floor(uv * cells);
            let odd = (i32(cell.x) + i32(cell.y)) & 1;
            return (fract(uv.x * cells.x) + f32(odd)) * 0.5;
        }
    }
}

// v0.x: progress, v0.y: softness, v0.z: 1 to invert, v0.w: the built-in
// pattern, or -1 for the picture; v1.xy: the canvas size.
@fragment
fn luma_wipe(in: Varyings) -> @location(0) vec4<f32> {
    let p = params.v[0];
    var level: f32;
    if (p.w < 0.0) {
        level = dot(textureSampleLevel(pattern, smp, in.uv, 0.0).rgb, LUMA);
    } else {
        level = built_in(i32(p.w), in.uv, params.v[1].xy);
    }
    level = clamp(select(level, 1.0 - level, p.z > 0.5), 0.0, 1.0);
    // The edge sweeps from below 0 to past 1 + softness, so the wipe
    // starts and ends whole.
    let t = p.x * (1.0 + p.y);
    let shown = select(f32(level < t), clamp((t - level) / p.y, 0.0, 1.0), p.y > 0.0);
    return mix(textureSampleLevel(before, smp, in.uv, 0.0), textureSampleLevel(after, smp, in.uv, 0.0), shown);
}

// v0.x: 1 once past the cut point, v0.y: 1 with a matte, v0.z: 1 to
// invert the matte, v0.w: 1 if there is a picture to draw on top.
@fragment
fn stinger(in: Varyings) -> @location(0) vec4<f32> {
    let p = params.v[0];
    let a = textureSampleLevel(before, smp, in.uv, 0.0);
    let b = textureSampleLevel(after, smp, in.uv, 0.0);
    var base = select(a, b, p.x > 0.5);
    if (p.y > 0.5) {
        let m = dot(textureSampleLevel(pattern, smp, in.uv, 0.0).rgb, LUMA);
        base = mix(a, b, clamp(select(m, 1.0 - m, p.z > 0.5), 0.0, 1.0));
    }
    let top = select(vec4<f32>(0.0), textureSampleLevel(overlay, smp, in.uv, 0.0), p.w > 0.5);
    return vec4<f32>(top.rgb + base.rgb * (1.0 - top.a), 1.0);
}
"#;

/// The fragment shaders, by entry point.
const PASSES: &[&str] = &["fade", "shift", "fade_to_color", "luma_wipe", "stinger"];

/// A stinger's video at this moment, drawn on canvases: its picture
/// (premultiplied), and its matte if it has one.
pub struct Overlay<'a> {
    pub picture: Option<&'a wgpu::Texture>,
    pub matte: Option<&'a wgpu::Texture>,
    /// The scenes have switched behind it (without a matte).
    pub cut: bool,
    pub invert: bool,
}

/// The id a stinger's video plays under in a session (not a valid source
/// id, so it can't clash with one).
pub(crate) fn stinger_id(file: &str) -> String {
    format!("stinger:{file}")
}

/// The transition passes for targets of one format, and the luma wipe
/// pictures they read.
pub struct Transitions {
    format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    pipelines: HashMap<&'static str, wgpu::RenderPipeline>,
    sampler: wgpu::Sampler,
    /// Luma wipe pictures by path; `None` if one could not be read (the
    /// pattern is used instead).
    pictures: HashMap<String, Option<wgpu::Texture>>,
    /// Bound when a pass reads no picture.
    blank: wgpu::Texture,
    /// Off-hot-path WGSL transition pipeline cache (Shader ABI 1).
    shaders: ShaderCache,
    /// Ping-pong textures for feedback WGSL transitions (`prev`, initialized
    /// to `before` on frame 0). Allocated only while a feedback shader runs.
    feedback: Option<TransitionFeedback>,
    /// Frame counter for non-feedback WGSL transitions.
    shader_run: Option<(crate::Time, u32)>,
}

struct TransitionFeedback {
    began: crate::Time,
    size: (u32, u32),
    frame: u32,
    prev: wgpu::Texture,
    out: wgpu::Texture,
}

impl Transitions {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        #[cfg(windows)]
        let _build = gpu.pipeline_build_guard();
        #[cfg(windows)]
        let _span = isocast_diagnostics::gpu_startup_span("pipelines.transitions");
        let device = &gpu.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("transitions"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("transition"),
            entries: &[
                texture(0),
                texture(1),
                texture(2),
                texture(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("transition"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipelines = PASSES
            .iter()
            .map(|&entry| {
                let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
                });
                (entry, pipeline)
            })
            .collect();
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("transition"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            format,
            layout,
            pipelines,
            sampler,
            pictures: HashMap::new(),
            blank: crate::filter::upload_image(gpu, 1, 1, &[0; 4]).expect("1x1 blank"),
            shaders: ShaderCache::new(gpu, format),
            feedback: None,
            shader_run: None,
        }
    }

    /// Pre-compile a WGSL transition shader on a background thread at apply
    /// time so switching scenes never waits on compilation.
    pub fn prewarm_shader(&self, gpu: &Gpu, file: &str) {
        self.shaders.prewarm(gpu, ShaderKind::Transition, file);
    }

    /// Evict cached WGSL transition shader entries (including failed ones)
    /// no longer referenced by the active setup.
    pub fn retain_shaders(&self, keep_file: impl Fn(&str) -> bool) {
        self.shaders.retain(|_, file| keep_file(file));
    }

    /// Drop any active temporal feedback textures when no transition is running.
    pub fn clear_feedback(&mut self) {
        self.feedback = None;
        self.shader_run = None;
    }

    #[cfg(test)]
    pub(crate) fn has_feedback(&self) -> bool {
        self.feedback.is_some()
    }

    /// Draw `kind` `progress` (0 to 1) of the way from the canvas `before`
    /// to `after` into `target` (all `canvas` sized), with a stinger's
    /// `overlay`. Move is drawn from layers instead ([`moved`]); here it
    /// fades. Returns the submission, to wait for.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::Texture,
        before: &wgpu::Texture,
        after: &wgpu::Texture,
        kind: &TransitionKind,
        progress: f32,
        overlay: Option<Overlay<'_>>,
        canvas: (u32, u32),
    ) -> wgpu::SubmissionIndex {
        let zero = crate::Time::from_nanos(0);
        self.draw_at(
            gpu, target, before, after, kind, progress, overlay, canvas, zero, zero, false,
        )
    }

    /// Draw `kind` with transition start `began` and current `tick` (used by
    /// Shader ABI 1 transitions for `globals.time`, `globals.frame`, and
    /// frame-0 initialization of `prev` to `before`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_at(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::Texture,
        before: &wgpu::Texture,
        after: &wgpu::Texture,
        kind: &TransitionKind,
        progress: f32,
        overlay: Option<Overlay<'_>>,
        canvas: (u32, u32),
        began: crate::Time,
        tick: crate::Time,
        sync_shaders: bool,
    ) -> wgpu::SubmissionIndex {
        let p = progress.clamp(0.0, 1.0);
        if let TransitionKind::Shader(shader) = kind
            && let Some(compiled) =
                self.shaders
                    .get_or_compile(gpu, ShaderKind::Transition, &shader.file, sync_shaders)
        {
            return self.draw_shader(
                gpu, target, before, after, &compiled, shader, p, canvas, began, tick,
            );
        }
        let mut params = [[0.0f32; 4]; PARAMS];
        let mut pattern = None;
        let mut picture = None;
        let entry = match kind {
            TransitionKind::Cut
            | TransitionKind::Fade
            | TransitionKind::Move(_)
            | TransitionKind::Keyframes(_) => {
                params[0][0] = p;
                "fade"
            }
            TransitionKind::Shader(shader) => {
                // Compiling in background or failed (warning already logged):
                // degrade gracefully to an eased crossfade with zero dropped frames.
                params[0][0] = shader.easing.apply(p).clamp(0.0, 1.0);
                "fade"
            }
            TransitionKind::Swipe(swipe) => {
                params = swipe_params(swipe, p);
                "shift"
            }
            TransitionKind::Slide(slide) => {
                // A spring or Bézier may overshoot. Beyond either edge
                // neither canvas covers the exposed strip.
                let t = slide.easing.apply(p).clamp(0.0, 1.0);
                let way = direction(slide.direction);
                // Both move: the old one out, the next one in behind it.
                params[0] = [
                    way[0] * t,
                    way[1] * t,
                    -way[0] * (1.0 - t),
                    -way[1] * (1.0 - t),
                ];
                params[1][0] = 1.0;
                "shift"
            }
            TransitionKind::FadeToColor(fade) => {
                let [r, g, b, _] = fade.color.rgba().unwrap_or([0.0, 0.0, 0.0, 1.0]);
                params[0] = [p, fade.switch_point / 100.0, 0.0, 0.0];
                params[1] = [r, g, b, 1.0];
                "fade_to_color"
            }
            TransitionKind::LumaWipe(wipe) => {
                let image = wipe
                    .image
                    .as_deref()
                    .and_then(|path| self.picture(gpu, path));
                let kind = match image {
                    Some(_) => -1.0,
                    None => pattern_index(wipe.pattern) as f32,
                };
                pattern = image.cloned();
                params[0] = [p, wipe.softness, f32::from(u8::from(wipe.invert)), kind];
                params[1] = [canvas.0 as f32, canvas.1 as f32, 0.0, 0.0];
                "luma_wipe"
            }
            TransitionKind::Stinger(_) => {
                let overlay = overlay.unwrap_or(Overlay {
                    picture: None,
                    matte: None,
                    cut: p >= 0.5,
                    invert: false,
                });
                let flag = |on: bool| f32::from(u8::from(on));
                params[0] = [
                    flag(overlay.cut),
                    flag(overlay.matte.is_some()),
                    flag(overlay.invert),
                    flag(overlay.picture.is_some()),
                ];
                pattern = overlay.matte.cloned();
                picture = overlay.picture.cloned();
                "stinger"
            }
        };
        let uniform: Vec<u8> = params
            .iter()
            .flatten()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("transition"),
                contents: &uniform,
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let view = |texture: &wgpu::Texture| texture.create_view(&Default::default());
        let views = [
            view(before),
            view(after),
            view(pattern.as_ref().unwrap_or(&self.blank)),
            view(picture.as_ref().unwrap_or(&self.blank)),
        ];
        let mut entries: Vec<wgpu::BindGroupEntry> = views
            .iter()
            .enumerate()
            .map(|(binding, view)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: wgpu::BindingResource::TextureView(view),
            })
            .collect();
        entries.push(wgpu::BindGroupEntry {
            binding: 4,
            resource: wgpu::BindingResource::Sampler(&self.sampler),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: 5,
            resource: buffer.as_entire_binding(),
        });
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transition"),
            layout: &self.layout,
            entries: &entries,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let target = view(target);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(entry),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipelines[entry]);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()])
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shader(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::Texture,
        before: &wgpu::Texture,
        after: &wgpu::Texture,
        compiled: &std::sync::Arc<crate::shader::CompiledShaderPipeline>,
        shader: &isocast_protocol::ShaderTransition,
        progress: f32,
        canvas: (u32, u32),
        began: crate::Time,
        tick: crate::Time,
    ) -> wgpu::SubmissionIndex {
        let eased = shader.easing.apply(progress);
        let elapsed = tick.saturating_since(began).as_secs_f32();
        let needs_feedback = shader.feedback || compiled.uses_prev;
        let mut encoder = gpu.device.create_command_encoder(&Default::default());

        if needs_feedback {
            let needs_init = self
                .feedback
                .as_ref()
                .is_none_or(|fb| fb.began != began || fb.size != canvas);
            if needs_init {
                let Ok(prev) = canvas_texture(gpu, self.format, canvas) else {
                    self.feedback = None;
                    self.encode_blit(gpu, &mut encoder, after, target);
                    return gpu.queue.submit([encoder.finish()]);
                };
                let Ok(out) = canvas_texture(gpu, self.format, canvas) else {
                    self.feedback = None;
                    self.encode_blit(gpu, &mut encoder, after, target);
                    return gpu.queue.submit([encoder.finish()]);
                };
                // Frame 0: initialize `prev` to `before` (copy when COPY_SRC
                // and same size, else blit so any TEXTURE_BINDING source works).
                if before.usage().contains(wgpu::TextureUsages::COPY_SRC)
                    && (before.width(), before.height()) == canvas
                {
                    encoder.copy_texture_to_texture(
                        before.as_image_copy(),
                        prev.as_image_copy(),
                        before.size(),
                    );
                } else {
                    self.encode_blit(gpu, &mut encoder, before, &prev);
                }
                self.feedback = Some(TransitionFeedback {
                    began,
                    size: canvas,
                    frame: 0,
                    prev,
                    out,
                });
            }
            let fb = self.feedback.as_ref().expect("initialized above");
            let globals = ShaderGlobals {
                size: [canvas.0 as f32, canvas.1 as f32],
                texel: [
                    1.0 / (canvas.0.max(1) as f32),
                    1.0 / (canvas.1.max(1) as f32),
                ],
                time: elapsed,
                frame: fb.frame,
                progress: eased,
            };
            self.shaders.encode_transition(
                gpu,
                &mut encoder,
                compiled,
                before,
                after,
                &fb.prev,
                &fb.out,
                globals,
                &shader.params,
            );
            // Blit `fb.out` into `target` via the built-in fade pass (p = 0)
            // so `target` only requires RENDER_ATTACHMENT (works on IOSurface /
            // DX12 / PNG targets alike).
            let out_tex = fb.out.clone();
            self.encode_blit(gpu, &mut encoder, &out_tex, target);
            let fb = self.feedback.as_mut().expect("initialized above");
            std::mem::swap(&mut fb.prev, &mut fb.out);
            fb.frame = fb.frame.wrapping_add(1);
        } else {
            self.feedback = None;
            let frame = match self.shader_run {
                Some((prev_began, n)) if prev_began == began => n,
                _ => 0,
            };
            self.shader_run = Some((began, frame.wrapping_add(1)));
            let globals = ShaderGlobals {
                size: [canvas.0 as f32, canvas.1 as f32],
                texel: [
                    1.0 / (canvas.0.max(1) as f32),
                    1.0 / (canvas.1.max(1) as f32),
                ],
                time: elapsed,
                frame,
                progress: eased,
            };
            self.shaders.encode_transition(
                gpu,
                &mut encoder,
                compiled,
                before,
                after,
                &self.blank,
                target,
                globals,
                &shader.params,
            );
        }

        gpu.queue.submit([encoder.finish()])
    }

    pub(crate) fn encode_blit(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
    ) {
        let params = [[0.0f32; 4]; PARAMS];
        let uniform: Vec<u8> = params
            .iter()
            .flatten()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("transition-blit"),
                contents: &uniform,
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let view = |tex: &wgpu::Texture| tex.create_view(&Default::default());
        let views = [view(src), view(src), view(&self.blank), view(&self.blank)];
        let entries = [
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&views[0]),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&views[1]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&views[2]),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&views[3]),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(&self.sampler),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: buffer.as_entire_binding(),
            },
        ];
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transition-blit"),
            layout: &self.layout,
            entries: &entries,
        });
        let dst_view = view(dst);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shader-transition-blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &dst_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipelines["fade"]);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }

    /// The luma wipe picture at `path` on the GPU, read on first use;
    /// `None` (said once) if it can't be.
    fn picture(&mut self, gpu: &Gpu, path: &str) -> Option<&wgpu::Texture> {
        self.pictures
            .entry(path.to_string())
            .or_insert_with(|| {
                let file = crate::record::expand_home(path);
                match crate::picture::load(&file, None) {
                    Ok(mut loaded) if !loaded.frames.is_empty() => {
                        if let Some(warning) = loaded.warning {
                            isocast_diagnostics::diagnostic!("warn"; "isocastd: luma wipe {warning}");
                        }
                        let (picture, _) = loaded.frames.remove(0);
                        match crate::filter::upload_image(
                            gpu,
                            picture.width,
                            picture.height,
                            &picture.rgba,
                        ) {
                            Ok(texture) => Some(texture),
                            Err(err) => {
                                isocast_diagnostics::diagnostic!("warn";
                                    "isocastd: a luma wipe uses its pattern instead: {err:#}"
                                );
                                None
                            }
                        }
                    }
                    Ok(_) => None,
                    Err(err) => {
                        isocast_diagnostics::diagnostic!("warn";
                            "isocastd: a luma wipe uses its pattern instead: {err:#}"
                        );
                        None
                    }
                }
            })
            .as_ref()
    }
}

/// One canvas width or height in `direction`, in texture coordinates (y
/// down).
fn direction(direction: Direction) -> [f32; 2] {
    match direction {
        Direction::Left => [-1.0, 0.0],
        Direction::Right => [1.0, 0.0],
        Direction::Up => [0.0, -1.0],
        Direction::Down => [0.0, 1.0],
    }
}

/// The `shift` pass's parameters for a swipe `p` of the way through.
fn swipe_params(swipe: &Swipe, p: f32) -> [[f32; 4]; PARAMS] {
    let t = swipe.easing.apply(p).clamp(0.0, 1.0);
    let way = direction(swipe.direction);
    let mut params = [[0.0; 4]; PARAMS];
    if swipe.swipe_in {
        // The next scene comes in from the far edge, over the old one.
        params[0] = [0.0, 0.0, -way[0] * (1.0 - t), -way[1] * (1.0 - t)];
        params[1][0] = 1.0;
    } else {
        // The old scene leaves, uncovering the next.
        params[0] = [way[0] * t, way[1] * t, 0.0, 0.0];
    }
    params
}

/// The shader's number for a built-in luma pattern.
fn pattern_index(pattern: LumaPattern) -> u32 {
    match pattern {
        LumaPattern::Horizontal => 0,
        LumaPattern::Vertical => 1,
        LumaPattern::Diagonal => 2,
        LumaPattern::BarnDoorHorizontal => 3,
        LumaPattern::BarnDoorVertical => 4,
        LumaPattern::Box => 5,
        LumaPattern::Circle => 6,
        LumaPattern::Diamond => 7,
        LumaPattern::Clock => 8,
        LumaPattern::BlindsHorizontal => 9,
        LumaPattern::BlindsVertical => 10,
        LumaPattern::Checkerboard => 11,
    }
}

/// What a layer of a scene is, for Move to find it in the other scene:
/// the item's key, and what it shows (its source or scene). Items without
/// a key are never matched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Identity {
    key: Option<String>,
    source: Option<String>,
    scene: Option<String>,
}

impl Identity {
    pub(crate) fn has_key(&self) -> bool {
        self.key.is_some()
    }
}

/// The identities of the layers `crate::scene::layers` makes for `scene`,
/// in the same order: one per visible item, parents before their
/// children.
pub fn identities(scene: &Scene) -> Vec<Identity> {
    fn walk(items: &[SceneItem], out: &mut Vec<Identity>) {
        for item in items.iter().filter(|item| item.visible) {
            out.push(Identity {
                key: item.key().map(str::to_string),
                source: item.source.clone(),
                scene: item.scene.clone(),
            });
            walk(&item.children, out);
        }
    }
    let mut out = Vec::new();
    walk(&scene.items, &mut out);
    out
}

/// Build the two canvas layers for a `keyframes` scene transition at raw
/// `progress` (0 to 1) over `duration_ms`. When only `exit` is set, the
/// outgoing canvas is drawn on top so it uncovers the incoming scene;
/// otherwise the incoming canvas is drawn over the outgoing one.
#[allow(clippy::too_many_arguments)]
pub fn keyframe_transition_layers<'a>(
    before: Option<&'a GpuFrame>,
    after: Option<&'a GpuFrame>,
    exit: Option<&Keyframes>,
    enter: Option<&Keyframes>,
    easing: Easing,
    duration_ms: u32,
    progress: f32,
    canvas: (u32, u32),
) -> Vec<Layer<'a>> {
    let size = [canvas.0 as f32, canvas.1 as f32];
    let make = |frame: Option<&'a GpuFrame>| Layer {
        frame,
        crop: Crop::default(),
        fit: Fit::Stretch,
        align: Align::Center,
        scale_filter: ScaleFilter::Bilinear,
        blend: Blend::Normal,
        size,
        transform: Affine::IDENTITY,
        opacity: 1.0,
        background: None,
        radius: [0.0; 4],
        border: None,
        shadow: None,
        shift: [0.0; 2],
        clip: None,
        zoom: None,
    };
    let mut before_layer = make(before);
    let mut after_layer = make(after);
    let p = progress.clamp(0.0, 1.0);
    if let Some(set) = exit
        && let Some(anim) = CompiledAnim::from_keyframe_set(set, easing, duration_ms, size)
    {
        anim.apply_to_layer(&mut before_layer, p);
    }
    if let Some(set) = enter
        && let Some(anim) = CompiledAnim::from_keyframe_set(set, easing, duration_ms, size)
    {
        anim.apply_to_layer(&mut after_layer, p);
    }
    if exit.is_some() && enter.is_none() {
        vec![after_layer, before_layer]
    } else {
        vec![before_layer, after_layer]
    }
}

/// One layer entering a Move transition, with its identity and optional
/// per-item `exit` (for outgoing) or `enter` (for incoming) animation.
pub(crate) struct MoveEntry<'a> {
    pub identity: Identity,
    pub layer: Layer<'a>,
    pub anim: Option<CompiledAnim>,
}

/// Tracks whether an outgoing canvas has already been captured for
/// `Transition::freeze_before`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FreezeGate {
    captured: Option<(u8, crate::Time)>,
}

impl FreezeGate {
    /// Returns true if the outgoing canvas must be rendered on this tick:
    /// always when `freeze_before` is false, or only on the first tick of a
    /// `freeze_before` transition.
    pub(crate) fn should_render_before(
        &mut self,
        feed: u8,
        began: crate::Time,
        freeze_before: bool,
    ) -> bool {
        if !freeze_before {
            self.captured = None;
            return true;
        }
        if self.captured == Some((feed, began)) {
            return false;
        }
        self.captured = Some((feed, began));
        true
    }

    pub(crate) fn clear(&mut self) {
        self.captured = None;
    }
}

/// Deterministic stagger window `(delay_ns, item_duration_ns)` for item
/// `index` of `count` in a `Move` transition lasting `duration_ns` with
/// per-item `stagger_ms`.
///
/// When `(count - 1) * stagger_ms` leaves at least one 60 fps tick (~17 ms,
/// or `duration_ns` if shorter), item `index` starts at `index * stagger_ms`
/// and every item gets identical motion duration `duration_ns - (count - 1) * stagger_ms`.
/// When the raw stagger span exceeds that budget, starts compress uniformly
/// across `[0, duration_ns - min_dur]` so every item still cascades in strict
/// deterministic order and receives a positive duration `>= min_dur`.
pub fn stagger_window(index: usize, count: usize, duration_ns: i64, stagger_ms: u32) -> (i64, i64) {
    let duration_ns = duration_ns.max(0);
    if stagger_ms == 0 || count <= 1 || duration_ns == 0 {
        return (0, duration_ns);
    }
    let idx = index.min(count - 1) as i128;
    let last = (count - 1) as i128;
    let stagger_ns = i128::from(stagger_ms) * 1_000_000;
    let min_dur = i128::from(duration_ns).clamp(1, 17_000_000);
    let max_span = (i128::from(duration_ns) - min_dur).max(0);
    let raw_span = last * stagger_ns;
    if raw_span <= max_span {
        let delay = (idx * stagger_ns) as i64;
        let item_dur = (i128::from(duration_ns) - raw_span) as i64;
        (delay, item_dur.max(1))
    } else {
        let delay = (idx * max_span / last) as i64;
        (delay, min_dur as i64)
    }
}

/// Configuration for one `Move` transition evaluation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoveSpec {
    pub began: crate::Time,
    pub duration_ms: u32,
    pub easing: Easing,
    pub stagger_ms: u32,
    pub freeze_before: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ClipPose {
    center: [f32; 2],
    size: [f32; 2],
    angle: f32,
    scale: f32,
    across: f32,
    radius: [f32; 4],
}

#[derive(Debug, Clone, Copy, Default)]
struct ClipVelocity {
    center: [f32; 2],
    size: [f32; 2],
    angle: f32,
    scale: f32,
    across: f32,
    radius: [f32; 4],
}

impl ClipPose {
    fn of(clip: LayerClip) -> Self {
        let p = Placement::of(clip.transform, clip.size);
        Self {
            center: p.center,
            size: clip.size,
            angle: p.angle,
            scale: p.scale,
            across: p.across,
            radius: clip.radius,
        }
    }

    fn to_layer_clip(self) -> LayerClip {
        let size = [self.size[0].max(0.0), self.size[1].max(0.0)];
        let transform = Affine::translate(self.center[0], self.center[1])
            .after(Affine::rotate(wrap_angle(self.angle).to_degrees()))
            .after(Affine::scale(self.scale))
            .after(Affine::scale_xy(self.across, 1.0))
            .after(Affine::translate(-size[0] / 2.0, -size[1] / 2.0));
        LayerClip {
            transform,
            size,
            radius: self.radius.map(|r| r.max(0.0)),
        }
    }
}

/// Complete continuous pose of a layer in a `Move` transition.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MovePose {
    pub center: [f32; 2],
    pub size: [f32; 2],
    pub angle: f32,
    pub scale: f32,
    pub across: f32,
    pub opacity: f32,
    pub crop: [f32; 4],
    pub background: Option<[f32; 4]>,
    pub border: Option<(f32, [f32; 4])>,
    pub radius: [f32; 4],
    pub shadow: Option<LayerShadow>,
    clip: Option<ClipPose>,
    /// How it is zoomed to the mouse: focus, amount and pull.
    zoom: Option<[f32; 4]>,
}

/// Time derivative of [`MovePose`] in units per second, carried across
/// mid-flight `Move` interrupts so springs maintain C¹ continuity.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MoveVelocity {
    pub center: [f32; 2],
    pub size: [f32; 2],
    pub angle: f32,
    pub scale: f32,
    pub across: f32,
    pub opacity: f32,
    pub crop: [f32; 4],
    pub background: [f32; 4],
    pub border_width: f32,
    pub border_color: [f32; 4],
    pub radius: [f32; 4],
    pub shadow_offset: [f32; 2],
    pub shadow_blur: f32,
    pub shadow_color: [f32; 4],
    clip: ClipVelocity,
    zoom: [f32; 4],
}

impl MoveVelocity {
    pub(crate) const ZERO: Self = Self {
        center: [0.0; 2],
        size: [0.0; 2],
        angle: 0.0,
        scale: 0.0,
        across: 0.0,
        opacity: 0.0,
        crop: [0.0; 4],
        background: [0.0; 4],
        border_width: 0.0,
        border_color: [0.0; 4],
        radius: [0.0; 4],
        shadow_offset: [0.0; 2],
        shadow_blur: 0.0,
        shadow_color: [0.0; 4],
        clip: ClipVelocity {
            center: [0.0; 2],
            size: [0.0; 2],
            angle: 0.0,
            scale: 0.0,
            across: 0.0,
            radius: [0.0; 4],
        },
        zoom: [0.0; 4],
    };
}

impl MovePose {
    pub(crate) fn of_layer(layer: &Layer<'_>) -> Self {
        let p = Placement::of(layer.transform, layer.size);
        let c = layer.crop;
        Self {
            center: p.center,
            size: layer.size,
            angle: p.angle,
            scale: p.scale,
            across: p.across,
            opacity: layer.opacity,
            crop: [c.left, c.top, c.right, c.bottom].map(|v| v as f32),
            background: layer.background,
            border: layer.border,
            radius: layer.radius,
            shadow: layer.shadow,
            clip: layer.clip.map(ClipPose::of),
            zoom: layer
                .zoom
                .map(|zoom| [zoom.focus[0], zoom.focus[1], zoom.amount, zoom.pull]),
        }
    }

    pub(crate) fn apply_to_layer<'a>(self, to: Layer<'a>) -> Layer<'a> {
        let size = [self.size[0].max(0.0), self.size[1].max(0.0)];
        let transform = Affine::translate(self.center[0], self.center[1])
            .after(Affine::rotate(wrap_angle(self.angle).to_degrees()))
            .after(Affine::scale(self.scale))
            .after(Affine::scale_xy(self.across, 1.0))
            .after(Affine::translate(-size[0] / 2.0, -size[1] / 2.0));
        Layer {
            crop: Crop {
                left: self.crop[0].round().max(0.0) as u32,
                top: self.crop[1].round().max(0.0) as u32,
                right: self.crop[2].round().max(0.0) as u32,
                bottom: self.crop[3].round().max(0.0) as u32,
            },
            size,
            transform,
            opacity: self.opacity.clamp(0.0, 1.0),
            background: self.background.map(|c| c.map(|v| v.clamp(0.0, 1.0))),
            radius: self.radius.map(|r| r.max(0.0)),
            border: self
                .border
                .map(|(w, c)| (w.max(0.0), c.map(|v| v.clamp(0.0, 1.0)))),
            shadow: self.shadow.map(|s| LayerShadow {
                offset: s.offset,
                blur: s.blur.max(0.0),
                color: s.color.map(|v| v.clamp(0.0, 1.0)),
            }),
            clip: self.clip.map(ClipPose::to_layer_clip),
            zoom: self.zoom.map(|[x, y, amount, pull]| crate::zoom::Zoom {
                focus: [x, y],
                amount: amount.max(1.0),
                pull,
                ring: to.zoom.and_then(|zoom| zoom.ring),
            }),
            ..to
        }
    }
}

/// Wrap an angle in radians into `[-PI, PI]` in `f64` so extreme easings
/// cannot lose precision past `2^27` or overflow `f32::to_degrees()`.
fn wrap_angle(angle: f32) -> f32 {
    use std::f64::consts::{PI, TAU};
    if !angle.is_finite() {
        return 0.0;
    }
    if (-std::f32::consts::PI..=std::f32::consts::PI).contains(&angle) {
        return angle;
    }
    ((f64::from(angle) + PI).rem_euclid(TAU) - PI) as f32
}

fn unwrap_angle(from: f32, to: f32) -> f32 {
    use std::f64::consts::{PI, TAU};
    if !from.is_finite() || !to.is_finite() {
        return if to.is_finite() {
            to
        } else if from.is_finite() {
            from
        } else {
            0.0
        };
    }
    let diff = f64::from(to) - f64::from(from);
    let f32_pi = f64::from(std::f32::consts::PI);
    if (-f32_pi..=f32_pi).contains(&diff) {
        return to;
    }
    // Constant-time reduction in f64: repeated `diff ± TAU` in f32 stalls
    // forever once `|diff| >= 2^27` (where half-ULP exceeds `TAU`), and
    // `to - from` in f32 can overflow for opposite-sign extremes.
    let wrapped = (diff + PI).rem_euclid(TAU) - PI;
    let out = (f64::from(from) + wrapped) as f32;
    if out.is_finite() { out } else { to }
}

fn eval_scalar(
    from: f32,
    vel0: f32,
    to: f32,
    easing: Easing,
    elapsed_ns: i64,
    duration_ns: i64,
) -> (f32, f32) {
    let (value, velocity) = if let Easing::Spring {
        stiffness,
        damping,
        mass,
    } = easing
    {
        let t_sec = (elapsed_ns.max(0) as f64 / 1e9) as f32;
        isocast_protocol::spring_eval(stiffness, damping, mass, t_sec, from, vel0, to)
    } else if duration_ns <= 0 || elapsed_ns >= duration_ns {
        (to, 0.0)
    } else if elapsed_ns <= 0 {
        (from, 0.0)
    } else {
        let dur_sec = (duration_ns as f64 / 1e9) as f32;
        let p = (elapsed_ns as f64 / duration_ns as f64).clamp(0.0, 1.0) as f32;
        let t = easing.apply(p);
        let delta = to - from;
        (from + delta * t, delta * easing.derivative(p) / dur_sec)
    };
    let fallback = if to.is_finite() { to } else { 0.0 };
    (
        if value.is_finite() { value } else { fallback },
        if velocity.is_finite() { velocity } else { 0.0 },
    )
}

fn eval_pose(
    from: &MovePose,
    vel0: &MoveVelocity,
    to: &MovePose,
    easing: Easing,
    elapsed_ns: i64,
    duration_ns: i64,
) -> (MovePose, MoveVelocity) {
    let s = |a: f32, v: f32, b: f32| eval_scalar(a, v, b, easing, elapsed_ns, duration_ns);
    let (cx, vcx) = s(from.center[0], vel0.center[0], to.center[0]);
    let (cy, vcy) = s(from.center[1], vel0.center[1], to.center[1]);
    let (sw, vsw) = s(from.size[0], vel0.size[0], to.size[0]);
    let (sh, vsh) = s(from.size[1], vel0.size[1], to.size[1]);
    let target_angle = unwrap_angle(from.angle, to.angle);
    let (angle, vangle) = s(from.angle, vel0.angle, target_angle);
    let (scale, vscale) = s(from.scale, vel0.scale, to.scale);
    let (across, vacross) = s(from.across, vel0.across, to.across);
    let (opacity, vopacity) = s(from.opacity, vel0.opacity, to.opacity);
    let mut crop = [0.0; 4];
    let mut vcrop = [0.0; 4];
    let mut radius = [0.0; 4];
    let mut vradius = [0.0; 4];
    for i in 0..4 {
        (crop[i], vcrop[i]) = s(from.crop[i], vel0.crop[i], to.crop[i]);
        (radius[i], vradius[i]) = s(from.radius[i], vel0.radius[i], to.radius[i]);
    }
    let clear = |c: [f32; 4]| [c[0], c[1], c[2], 0.0];
    let mut vbackground = [0.0; 4];
    let background = match (from.background, to.background) {
        (None, None) => None,
        (a, b) => {
            let a = a.unwrap_or_else(|| clear(b.unwrap_or_default()));
            let b = b.unwrap_or_else(|| clear(a));
            let mut out = [0.0; 4];
            for i in 0..4 {
                (out[i], vbackground[i]) = s(a[i], vel0.background[i], b[i]);
            }
            Some(out)
        }
    };
    let mut vborder_w = 0.0;
    let mut vborder_c = [0.0; 4];
    let border = match (from.border, to.border) {
        (None, None) => None,
        (a, b) => {
            let (wa, ca) = a.unwrap_or((0.0, b.map_or([0.0; 4], |b| b.1)));
            let (wb, cb) = b.unwrap_or((0.0, ca));
            let w;
            (w, vborder_w) = s(wa, vel0.border_width, wb);
            let mut c = [0.0; 4];
            for i in 0..4 {
                (c[i], vborder_c[i]) = s(ca[i], vel0.border_color[i], cb[i]);
            }
            Some((w, c))
        }
    };
    let mut vsh_off = [0.0; 2];
    let mut vsh_blur = 0.0;
    let mut vsh_col = [0.0; 4];
    let shadow = match (from.shadow, to.shadow) {
        (None, None) => None,
        (a, b) => {
            let none = |other: LayerShadow| LayerShadow {
                color: clear(other.color),
                ..other
            };
            let a = a.unwrap_or_else(|| none(b.expect("one shadow")));
            let b = b.unwrap_or_else(|| none(a));
            let (ox, vox) = s(a.offset[0], vel0.shadow_offset[0], b.offset[0]);
            let (oy, voy) = s(a.offset[1], vel0.shadow_offset[1], b.offset[1]);
            let (blur, vblur) = s(a.blur, vel0.shadow_blur, b.blur);
            vsh_off = [vox, voy];
            vsh_blur = vblur;
            let mut col = [0.0; 4];
            for i in 0..4 {
                (col[i], vsh_col[i]) = s(a.color[i], vel0.shadow_color[i], b.color[i]);
            }
            Some(LayerShadow {
                offset: [ox, oy],
                blur,
                color: col,
            })
        }
    };
    let mut vclip = ClipVelocity::default();
    let clip = match (from.clip, to.clip) {
        (Some(a), Some(b)) => {
            let (ccx, vccx) = s(a.center[0], vel0.clip.center[0], b.center[0]);
            let (ccy, vccy) = s(a.center[1], vel0.clip.center[1], b.center[1]);
            let (csw, vcsw) = s(a.size[0], vel0.clip.size[0], b.size[0]);
            let (csh, vcsh) = s(a.size[1], vel0.clip.size[1], b.size[1]);
            let (cang, vcang) = s(a.angle, vel0.clip.angle, unwrap_angle(a.angle, b.angle));
            let (csc, vcsc) = s(a.scale, vel0.clip.scale, b.scale);
            let (cac, vcac) = s(a.across, vel0.clip.across, b.across);
            let mut crad = [0.0; 4];
            let mut vcrad = [0.0; 4];
            for i in 0..4 {
                (crad[i], vcrad[i]) = s(a.radius[i], vel0.clip.radius[i], b.radius[i]);
            }
            vclip = ClipVelocity {
                center: [vccx, vccy],
                size: [vcsw, vcsh],
                angle: vcang,
                scale: vcsc,
                across: vcac,
                radius: vcrad,
            };
            Some(ClipPose {
                center: [ccx, ccy],
                size: [csw, csh],
                angle: cang,
                scale: csc,
                across: cac,
                radius: crad,
            })
        }
        (a, b) => b.or(a),
    };
    // A scene that isn't zoomed is one that is, enlarged once.
    let mut vzoom = [0.0; 4];
    let zoom = from.zoom.or(to.zoom).map(|any| {
        let none = [any[0], any[1], 1.0, 0.0];
        let (a, b) = (from.zoom.unwrap_or(none), to.zoom.unwrap_or(none));
        std::array::from_fn(|i| {
            let (value, velocity) = s(a[i], vel0.zoom[i], b[i]);
            vzoom[i] = velocity;
            value
        })
    });
    let pose = MovePose {
        center: [cx, cy],
        size: [sw, sh],
        angle,
        scale,
        across,
        opacity,
        crop,
        background,
        border,
        radius,
        shadow,
        clip,
        zoom,
    };
    let vel = MoveVelocity {
        center: [vcx, vcy],
        size: [vsw, vsh],
        angle: vangle,
        scale: vscale,
        across: vacross,
        opacity: vopacity,
        crop: vcrop,
        background: vbackground,
        border_width: vborder_w,
        border_color: vborder_c,
        radius: vradius,
        shadow_offset: vsh_off,
        shadow_blur: vsh_blur,
        shadow_color: vsh_col,
        clip: vclip,
        zoom: vzoom,
    };
    (pose, vel)
}

#[derive(Clone)]
struct TrackedMoveItem {
    identity: Identity,
    start_pose: MovePose,
    start_vel: MoveVelocity,
    target_pose: MovePose,
    delay_ns: i64,
    item_dur_ns: i64,
}

struct ActiveMove {
    spec: MoveSpec,
    ends: crate::Time,
    interrupted: bool,
    /// Captured starting poses & velocities at `spec.began` (populated on
    /// mid-flight interrupts and `freeze_before`).
    captured: Vec<(Identity, MovePose, MoveVelocity)>,
    /// Live items from the most recent evaluation, sampled analytically on a
    /// subsequent interrupt.
    items: Vec<TrackedMoveItem>,
}

impl ActiveMove {
    fn sample_all(&self, at: crate::Time) -> Vec<(Identity, MovePose, MoveVelocity)> {
        let elapsed_total = at
            .as_nanos()
            .saturating_sub(self.spec.began.as_nanos())
            .max(0);
        self.items
            .iter()
            .map(|item| {
                let local = (elapsed_total - item.delay_ns).max(0);
                let (mut pose, vel) = eval_pose(
                    &item.start_pose,
                    &item.start_vel,
                    &item.target_pose,
                    self.spec.easing,
                    local,
                    item.item_dur_ns,
                );
                pose.angle = wrap_angle(pose.angle);
                if let Some(clip) = &mut pose.clip {
                    clip.angle = wrap_angle(clip.angle);
                }
                (item.identity.clone(), pose, vel)
            })
            .collect()
    }
}

/// Stateful, interruptible evaluator for `TransitionKind::Move` transitions.
/// Captures exact live pose and velocity across mid-flight A -> B -> C
/// switches, applies deterministic per-item `stagger_ms`, and honors
/// `freeze_before` and per-item `enter`/`exit` animations.
#[derive(Default)]
pub(crate) struct MoveTracker {
    active: Option<ActiveMove>,
}

impl MoveTracker {
    /// Reset state once no transition is running.
    pub(crate) fn clear(&mut self) {
        self.active = None;
    }

    /// Sample the current tracked `(MovePose, MoveVelocity)` of `identity` at
    /// `at`, if active (used by tests to verify velocity continuity).
    #[cfg(test)]
    pub(crate) fn sample_item(
        &self,
        identity: &Identity,
        at: crate::Time,
    ) -> Option<(MovePose, MoveVelocity)> {
        let active = self.active.as_ref()?;
        let item = active.items.iter().find(|it| &it.identity == identity)?;
        let elapsed_total = at
            .as_nanos()
            .saturating_sub(active.spec.began.as_nanos())
            .max(0);
        let local = (elapsed_total - item.delay_ns).max(0);
        Some(eval_pose(
            &item.start_pose,
            &item.start_vel,
            &item.target_pose,
            active.spec.easing,
            local,
            item.item_dur_ns,
        ))
    }

    /// Evaluate the `Move` transition `spec` at `tick`, returning the composed
    /// layers in draw order.
    pub(crate) fn evaluate<'a>(
        &mut self,
        spec: MoveSpec,
        tick: crate::Time,
        before: Vec<MoveEntry<'a>>,
        after: Vec<MoveEntry<'a>>,
    ) -> Vec<Layer<'a>> {
        let duration_ns = i64::from(spec.duration_ms) * 1_000_000;
        let same_run = self
            .active
            .as_ref()
            .is_some_and(|a| a.spec.began == spec.began);
        if !same_run {
            let prev_in_flight = self
                .active
                .as_ref()
                .filter(|prev| spec.began.as_nanos() < prev.ends.as_nanos());
            let (interrupted, captured) = match prev_in_flight {
                Some(prev) => (true, prev.sample_all(spec.began)),
                None if spec.freeze_before => (
                    false,
                    before
                        .iter()
                        .map(|e| {
                            (
                                e.identity.clone(),
                                MovePose::of_layer(&e.layer),
                                MoveVelocity::ZERO,
                            )
                        })
                        .collect(),
                ),
                None => (false, Vec::new()),
            };
            self.active = Some(ActiveMove {
                spec,
                ends: crate::Time::from_nanos(spec.began.as_nanos().saturating_add(duration_ns)),
                interrupted,
                captured,
                items: Vec::new(),
            });
        }
        let active = self.active.as_mut().expect("active initialized");
        active.spec = spec;
        let interrupted = active.interrupted;
        let captured = &active.captured;

        let matched_key = |identity: &Identity| identity.key.is_some();
        let partner: Vec<Option<usize>> = before
            .iter()
            .map(|entry| {
                matched_key(&entry.identity)
                    .then(|| {
                        after
                            .iter()
                            .position(|other| other.identity == entry.identity)
                    })
                    .flatten()
            })
            .collect();
        let mut before_slots: Vec<Option<(Identity, Layer<'a>, Option<CompiledAnim>)>> = before
            .into_iter()
            .map(|entry| Some((entry.identity, entry.layer, entry.anim)))
            .collect();
        let mut follows: Vec<Vec<usize>> = vec![Vec::new(); after.len() + 1];
        let mut below = after.len();
        for (i, partner) in partner.iter().enumerate() {
            match partner {
                Some(j) => below = *j,
                None => follows[below].push(i),
            }
        }
        let unmatched_before_count: usize = follows.iter().map(Vec::len).sum();
        let total_slots = after.len() + unmatched_before_count;
        let elapsed_total = tick.as_nanos().saturating_sub(spec.began.as_nanos()).max(0);

        let mut out = Vec::with_capacity(total_slots);
        let mut next_items = Vec::with_capacity(total_slots);
        let mut slot_idx = 0usize;

        let find_captured = |id: &Identity| -> Option<(MovePose, MoveVelocity)> {
            matched_key(id)
                .then(|| {
                    captured
                        .iter()
                        .find(|(cid, _, _)| cid == id)
                        .map(|(_, p, v)| (*p, *v))
                })
                .flatten()
        };

        let anim_progress = |anim: &CompiledAnim, local_ns: i64, window_ns: i64| -> f32 {
            let window_ms = (window_ns / 1_000_000).max(0) as u32;
            let item_dur = anim.duration_ms();
            let eff_ns = if item_dur > 0 && window_ms > 0 && item_dur < window_ms {
                i64::from(item_dur) * 1_000_000
            } else {
                window_ns
            };
            if eff_ns <= 0 {
                1.0
            } else {
                (local_ns as f64 / eff_ns as f64).clamp(0.0, 1.0) as f32
            }
        };

        let emit_outgoing =
            |indices: &[usize],
             before_slots: &mut [Option<(Identity, Layer<'a>, Option<CompiledAnim>)>],
             slot_idx: &mut usize,
             out: &mut Vec<Layer<'a>>,
             next_items: &mut Vec<TrackedMoveItem>| {
                for &i in indices {
                    if let Some((identity, mut layer, exit_anim)) = before_slots[i].take() {
                        let (delay_ns, item_dur_ns) =
                            stagger_window(*slot_idx, total_slots, duration_ns, spec.stagger_ms);
                        *slot_idx += 1;
                        let mut start_vel = MoveVelocity::ZERO;
                        let mut from_interrupt = false;
                        if let Some((cap_pose, cap_vel)) = find_captured(&identity)
                            && (interrupted || spec.freeze_before)
                        {
                            layer = cap_pose.apply_to_layer(layer);
                            if interrupted {
                                start_vel = cap_vel;
                                from_interrupt = true;
                            }
                        }
                        let eff_delay = if from_interrupt { 0 } else { delay_ns };
                        let eff_dur = if from_interrupt {
                            duration_ns
                        } else {
                            item_dur_ns
                        };
                        let local_ns = (elapsed_total - eff_delay).max(0);
                        let start_pose = MovePose::of_layer(&layer);
                        match exit_anim {
                            Some(anim) => {
                                let p = anim_progress(&anim, local_ns, eff_dur);
                                anim.apply_to_layer(&mut layer, p);
                                let cur = MovePose::of_layer(&layer);
                                if identity.key.is_some() {
                                    next_items.push(TrackedMoveItem {
                                        identity,
                                        start_pose: cur,
                                        start_vel: MoveVelocity::ZERO,
                                        target_pose: cur,
                                        delay_ns: eff_delay,
                                        item_dur_ns: eff_dur,
                                    });
                                }
                            }
                            None => {
                                let mut target = start_pose;
                                target.opacity = 0.0;
                                let (live_pose, _) = eval_pose(
                                    &start_pose,
                                    &start_vel,
                                    &target,
                                    spec.easing,
                                    local_ns,
                                    eff_dur,
                                );
                                layer = live_pose.apply_to_layer(layer);
                                if identity.key.is_some() {
                                    next_items.push(TrackedMoveItem {
                                        identity,
                                        start_pose,
                                        start_vel,
                                        target_pose: target,
                                        delay_ns: eff_delay,
                                        item_dur_ns: eff_dur,
                                    });
                                }
                            }
                        }
                        out.push(layer);
                    }
                }
            };

        emit_outgoing(
            &follows[after.len()],
            &mut before_slots,
            &mut slot_idx,
            &mut out,
            &mut next_items,
        );

        for (j, entry) in after.into_iter().enumerate() {
            let (delay_ns, item_dur_ns) =
                stagger_window(slot_idx, total_slots, duration_ns, spec.stagger_ms);
            slot_idx += 1;
            let from_before = partner
                .iter()
                .position(|p| *p == Some(j))
                .and_then(|i| before_slots[i].take())
                .map(|(_, layer, _)| layer);
            let from_captured = find_captured(&entry.identity);
            let local_ns = (elapsed_total - delay_ns).max(0);
            let target_pose = MovePose::of_layer(&entry.layer);

            let matched_start: Option<(MovePose, MoveVelocity)> = match (from_captured, from_before)
            {
                (Some((cap_pose, cap_vel)), _) if interrupted || spec.freeze_before => {
                    Some((cap_pose, cap_vel))
                }
                (_, Some(from_layer)) => {
                    Some((MovePose::of_layer(&from_layer), MoveVelocity::ZERO))
                }
                (Some((cap_pose, cap_vel)), None) => Some((cap_pose, cap_vel)),
                (None, None) => None,
            };

            match matched_start {
                Some((start_pose, start_vel)) => {
                    // For an interrupted item already carrying velocity, begin
                    // moving immediately at the interrupt tick so it never
                    // stalls mid-air waiting on stagger.
                    let eff_delay = if interrupted { 0 } else { delay_ns };
                    let eff_local = (elapsed_total - eff_delay).max(0);
                    let eff_dur = if interrupted {
                        duration_ns
                    } else {
                        item_dur_ns
                    };
                    let (live_pose, _) = eval_pose(
                        &start_pose,
                        &start_vel,
                        &target_pose,
                        spec.easing,
                        eff_local,
                        eff_dur,
                    );
                    if entry.identity.key.is_some() {
                        next_items.push(TrackedMoveItem {
                            identity: entry.identity,
                            start_pose,
                            start_vel,
                            target_pose,
                            delay_ns: eff_delay,
                            item_dur_ns: eff_dur,
                        });
                    }
                    out.push(live_pose.apply_to_layer(entry.layer));
                }
                None => {
                    let mut layer = entry.layer;
                    match entry.anim {
                        Some(anim) => {
                            let p = anim_progress(&anim, local_ns, item_dur_ns);
                            anim.apply_to_layer(&mut layer, p);
                            let cur = MovePose::of_layer(&layer);
                            if entry.identity.key.is_some() {
                                next_items.push(TrackedMoveItem {
                                    identity: entry.identity,
                                    start_pose: cur,
                                    start_vel: MoveVelocity::ZERO,
                                    target_pose: cur,
                                    delay_ns,
                                    item_dur_ns,
                                });
                            }
                        }
                        None => {
                            let mut start = target_pose;
                            start.opacity = 0.0;
                            let (live_pose, _) = eval_pose(
                                &start,
                                &MoveVelocity::ZERO,
                                &target_pose,
                                spec.easing,
                                local_ns,
                                item_dur_ns,
                            );
                            layer = live_pose.apply_to_layer(layer);
                            if entry.identity.key.is_some() {
                                next_items.push(TrackedMoveItem {
                                    identity: entry.identity,
                                    start_pose: start,
                                    start_vel: MoveVelocity::ZERO,
                                    target_pose,
                                    delay_ns,
                                    item_dur_ns,
                                });
                            }
                        }
                    }
                    out.push(layer);
                }
            }
            emit_outgoing(
                &follows[j],
                &mut before_slots,
                &mut slot_idx,
                &mut out,
                &mut next_items,
            );
        }

        active.items = next_items;
        out
    }
}

/// The layers of a Move transition with unmatched items honoring their own
/// `exit` / `enter` animations (falling back to opacity fade when unset).
pub(crate) fn moved_with_anims<'a>(
    before: Vec<MoveEntry<'a>>,
    after: Vec<MoveEntry<'a>>,
    raw_progress: f32,
    eased_t: f32,
    move_duration_ms: u32,
) -> Vec<Layer<'a>> {
    let matched = |identity: &Identity| identity.key.is_some();
    let partner: Vec<Option<usize>> = before
        .iter()
        .map(|entry| {
            matched(&entry.identity)
                .then(|| {
                    after
                        .iter()
                        .position(|other| other.identity == entry.identity)
                })
                .flatten()
        })
        .collect();
    let mut before: Vec<Option<(Layer<'a>, Option<CompiledAnim>)>> = before
        .into_iter()
        .map(|entry| Some((entry.layer, entry.anim)))
        .collect();
    let mut follows: Vec<Vec<usize>> = vec![Vec::new(); after.len() + 1];
    let mut below = after.len();
    for (i, partner) in partner.iter().enumerate() {
        match partner {
            Some(j) => below = *j,
            None => follows[below].push(i),
        }
    }
    let anim_progress = |anim: &CompiledAnim| {
        let item_dur = anim.duration_ms();
        if item_dur > 0 && move_duration_ms > 0 && item_dur < move_duration_ms {
            (raw_progress * move_duration_ms as f32 / item_dur as f32).clamp(0.0, 1.0)
        } else {
            raw_progress.clamp(0.0, 1.0)
        }
    };
    let mut out = Vec::new();
    let emit_outgoing =
        |out: &mut Vec<Layer<'a>>,
         indices: &[usize],
         before: &mut [Option<(Layer<'a>, Option<CompiledAnim>)>]| {
            for &i in indices {
                if let Some((mut layer, anim)) = before[i].take() {
                    match anim {
                        Some(exit_anim) => {
                            exit_anim.apply_to_layer(&mut layer, anim_progress(&exit_anim))
                        }
                        None => layer.opacity *= (1.0 - eased_t).clamp(0.0, 1.0),
                    }
                    out.push(layer);
                }
            }
        };
    emit_outgoing(&mut out, &follows[after.len()], &mut before);
    for (j, entry) in after.into_iter().enumerate() {
        let from = partner
            .iter()
            .position(|partner| *partner == Some(j))
            .and_then(|i| before[i].take())
            .map(|(layer, _)| layer);
        match from {
            Some(from) => out.push(between(&from, entry.layer, eased_t)),
            None => {
                let mut layer = entry.layer;
                match entry.anim {
                    Some(enter_anim) => {
                        enter_anim.apply_to_layer(&mut layer, anim_progress(&enter_anim))
                    }
                    None => layer.opacity *= eased_t.clamp(0.0, 1.0),
                }
                out.push(layer);
            }
        }
        emit_outgoing(&mut out, &follows[j], &mut before);
    }
    out
}

/// The layers of a Move `t` (eased, 0 to 1) of the way from the layers
/// `before` to `after` (each with its identity): an item in both scenes
/// moves, resizes, turns and fades between its two looks; an item in only
/// one fades out or in. Drawn in the next scene's order, each item only
/// in the old scene just above the item it was above there.
pub fn moved<'a>(
    before: Vec<(Identity, Layer<'a>)>,
    after: Vec<(Identity, Layer<'a>)>,
    t: f32,
) -> Vec<Layer<'a>> {
    let wrap = |list: Vec<(Identity, Layer<'a>)>| {
        list.into_iter()
            .map(|(identity, layer)| MoveEntry {
                identity,
                layer,
                anim: None,
            })
            .collect()
    };
    moved_with_anims(wrap(before), wrap(after), t, t, 0)
}

/// `to` with its place, size, crop, opacity and style `t` of the way from
/// `from`'s.
fn between<'a>(from: &Layer<'_>, to: Layer<'a>, t: f32) -> Layer<'a> {
    let mix = |a: f32, b: f32| a + (b - a) * t;
    let mix4 = |a: [f32; 4], b: [f32; 4]| [0, 1, 2, 3].map(|i| mix(a[i], b[i]));
    let (size, transform) = moved_box((from.transform, from.size), (to.transform, to.size), t);
    // A clip in both scenes moves with it; one in either stays.
    let clip = match (from.clip, to.clip) {
        (Some(a), Some(b)) => {
            let (size, transform) = moved_box((a.transform, a.size), (b.transform, b.size), t);
            Some(LayerClip {
                transform,
                size,
                radius: mix4(a.radius, b.radius),
            })
        }
        (a, b) => b.or(a),
    };
    let crop = |a: u32, b: u32| mix(a as f32, b as f32).round().max(0.0) as u32;
    let clear = |color: [f32; 4]| [color[0], color[1], color[2], 0.0];
    let background = match (from.background, to.background) {
        (None, None) => None,
        (a, b) => {
            let (a, b) = (
                a.unwrap_or_else(|| clear(b.unwrap_or_default())),
                b.unwrap_or_else(|| clear(a.unwrap_or_default())),
            );
            Some(mix4(a, b))
        }
    };
    let border = match (from.border, to.border) {
        (None, None) => None,
        (a, b) => {
            let (wa, ca) = a.unwrap_or((0.0, b.map_or([0.0; 4], |b| b.1)));
            let (wb, cb) = b.unwrap_or((0.0, ca));
            Some((mix(wa, wb), mix4(ca, cb)))
        }
    };
    let shadow = match (from.shadow, to.shadow) {
        (None, None) => None,
        (a, b) => {
            let none = |other: LayerShadow| LayerShadow {
                color: clear(other.color),
                ..other
            };
            let a = a.unwrap_or_else(|| none(b.expect("one shadow")));
            let b = b.unwrap_or_else(|| none(a));
            Some(LayerShadow {
                offset: [mix(a.offset[0], b.offset[0]), mix(a.offset[1], b.offset[1])],
                blur: mix(a.blur, b.blur),
                color: mix4(a.color, b.color),
            })
        }
    };
    Layer {
        crop: isocast_protocol::Crop {
            left: crop(from.crop.left, to.crop.left),
            top: crop(from.crop.top, to.crop.top),
            right: crop(from.crop.right, to.crop.right),
            bottom: crop(from.crop.bottom, to.crop.bottom),
        },
        size,
        transform,
        opacity: mix(from.opacity, to.opacity),
        background,
        radius: mix4(from.radius, to.radius),
        border,
        shadow,
        clip,
        ..to
    }
}

/// A box (its transform and size) `t` of the way from one place to
/// another: moving its centre, turning the shorter way round, scaling and
/// resizing. A box flipped at only one end turns over about its upright
/// axis, edge on halfway.
fn moved_box(from: (Affine, [f32; 2]), to: (Affine, [f32; 2]), t: f32) -> ([f32; 2], Affine) {
    let mix = |a: f32, b: f32| a + (b - a) * t;
    let (a, b) = (Placement::of(from.0, from.1), Placement::of(to.0, to.1));
    let mut turn = b.angle - a.angle;
    if turn > std::f32::consts::PI {
        turn -= std::f32::consts::TAU;
    } else if turn < -std::f32::consts::PI {
        turn += std::f32::consts::TAU;
    }
    let size = [mix(from.1[0], to.1[0]), mix(from.1[1], to.1[1])];
    let center = [mix(a.center[0], b.center[0]), mix(a.center[1], b.center[1])];
    let transform = Affine::translate(center[0], center[1])
        .after(Affine::rotate((a.angle + turn * t).to_degrees()))
        .after(Affine::scale(mix(a.scale, b.scale)))
        .after(Affine::scale_xy(mix(a.across, b.across), 1.0))
        .after(Affine::translate(-size[0] / 2.0, -size[1] / 2.0));
    (size, transform)
}

/// Where a layer is on the canvas: its centre, how far it is turned
/// (radians, clockwise), how much it is scaled, and whether it is
/// mirrored left to right before that (`across` −1, else 1). Layers are
/// only moved, turned, scaled evenly and flipped, so this describes their
/// transform whole: a flip top to bottom reads as one left to right,
/// turned half way round.
struct Placement {
    center: [f32; 2],
    angle: f32,
    scale: f32,
    across: f32,
}

impl Placement {
    fn of(transform: Affine, size: [f32; 2]) -> Self {
        let [a, b, tx, c, d, ty] = transform.0;
        let (w, h) = (size[0] / 2.0, size[1] / 2.0);
        // A mirror negates the first column (a, c), so undo it before
        // reading the angle.
        let across = if a * d - b * c < 0.0 { -1.0 } else { 1.0 };
        Self {
            center: [a * w + b * h + tx, c * w + d * h + ty],
            angle: (across * c).atan2(across * a),
            scale: a.hypot(c),
            across,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_protocol::{Align, Blend, Crop, Fit, ScaleFilter};

    fn layer(x: f32, y: f32, size: f32, rotate: f32, opacity: f32) -> Layer<'static> {
        Layer {
            frame: None,
            crop: Crop::default(),
            fit: Fit::Stretch,
            align: Align::Center,
            scale_filter: ScaleFilter::Bilinear,
            blend: Blend::Normal,
            size: [size, size],
            transform: Affine::translate(x + size / 2.0, y + size / 2.0)
                .after(Affine::rotate(rotate))
                .after(Affine::translate(-size / 2.0, -size / 2.0)),
            opacity,
            background: Some([1.0, 0.0, 0.0, 1.0]),
            radius: [0.0; 4],
            border: None,
            shadow: None,
            shift: [0.0; 2],
            clip: None,
            zoom: None,
        }
    }

    fn id(key: &str) -> Identity {
        Identity {
            key: Some(key.into()),
            source: Some(key.into()),
            scene: None,
        }
    }

    #[test]
    fn matched_items_move_between_their_places() {
        let before = vec![(id("a"), layer(0.0, 0.0, 100.0, 0.0, 1.0))];
        let after = vec![(id("a"), layer(200.0, 100.0, 50.0, 90.0, 0.5))];
        let out = moved(before, after, 0.5);
        assert_eq!(out.len(), 1);
        let place = Placement::of(out[0].transform, out[0].size);
        // Centres (50, 50) and (225, 125); sizes 100 and 50.
        assert!((place.center[0] - 137.5).abs() < 1e-3, "{:?}", place.center);
        assert!((place.center[1] - 87.5).abs() < 1e-3, "{:?}", place.center);
        assert!((place.angle.to_degrees() - 45.0).abs() < 1e-3);
        assert_eq!(out[0].size, [75.0, 75.0]);
        assert_eq!(out[0].opacity, 0.75);
    }

    /// A 100-pixel `layer` at `x`, turned `rotate` degrees and flipped
    /// about its centre.
    fn flipped(x: f32, rotate: f32, horizontal: bool, vertical: bool) -> Layer<'static> {
        let mut out = layer(x, 0.0, 100.0, 0.0, 1.0);
        out.transform = Affine::translate(x + 50.0, 50.0)
            .after(Affine::rotate(rotate))
            .after(Affine::flip(horizontal, vertical))
            .after(Affine::translate(-50.0, -50.0));
        out
    }

    fn determinant(transform: Affine) -> f32 {
        let [a, b, _, c, d, _] = transform.0;
        a * d - b * c
    }

    #[test]
    fn flipped_items_stay_flipped_as_they_move() {
        // Left to right at one end, top to bottom (and turned) at the other.
        let from = || flipped(0.0, 0.0, true, false);
        let to = || flipped(200.0, 90.0, false, true);
        let at = |t| moved(vec![(id("a"), from())], vec![(id("a"), to())], t)[0].transform;
        for (t, want) in [(0.0, from().transform), (1.0, to().transform)] {
            let got = at(t);
            for (g, w) in got.0.iter().zip(want.0) {
                assert!((g - w).abs() < 1e-3, "at {t}: {got:?}");
            }
        }
        assert!(determinant(at(0.5)) < 0.0, "{:?}", at(0.5));
    }

    #[test]
    fn an_item_flipped_at_one_end_turns_over() {
        let at = |t| {
            let before = vec![(id("a"), flipped(0.0, 0.0, false, false))];
            let after = vec![(id("a"), flipped(0.0, 0.0, true, false))];
            determinant(moved(before, after, t)[0].transform)
        };
        assert!(at(0.25) > 0.0);
        assert!(at(0.5).abs() < 1e-6, "edge on halfway");
        assert!(at(0.75) < 0.0);
    }

    #[test]
    fn unmatched_items_fade_and_keep_their_place_in_the_order() {
        // Old: bg-old, a, logo; new: bg-new, a.
        let before = vec![
            (id("bg-old"), layer(0.0, 0.0, 10.0, 0.0, 1.0)),
            (id("a"), layer(0.0, 0.0, 10.0, 0.0, 1.0)),
            (id("logo"), layer(0.0, 0.0, 10.0, 0.0, 1.0)),
        ];
        let after = vec![
            (id("bg-new"), layer(0.0, 0.0, 10.0, 0.0, 1.0)),
            (id("a"), layer(0.0, 0.0, 10.0, 0.0, 1.0)),
        ];
        let out = moved(before, after, 0.25);
        let opacities: Vec<f32> = out.iter().map(|l| l.opacity).collect();
        // bg-old fading out first, bg-new fading in, a, then the logo
        // still above a.
        assert_eq!(opacities, [0.75, 0.25, 1.0, 0.75]);
    }

    #[test]
    fn the_same_key_showing_something_else_is_not_matched() {
        let mut other = id("a");
        other.source = Some("b".into());
        let before = vec![(id("a"), layer(0.0, 0.0, 10.0, 0.0, 1.0))];
        let after = vec![(other, layer(50.0, 0.0, 10.0, 0.0, 1.0))];
        let out = moved(before, after, 0.5);
        assert_eq!(out.len(), 2);
    }
    #[test]
    fn keyframes_transition_evaluates_per_frame_offsets_and_single_sided_order() {
        let exit = isocast_protocol::built_in_keyframes("slide-out-left").unwrap();
        let enter = isocast_protocol::built_in_keyframes("slide-in-right").unwrap();
        let canvas = (1000, 500);
        // Halfway linearly: outgoing shifted -500 px, incoming shifted +500 px.
        let layers = keyframe_transition_layers(
            None,
            None,
            Some(exit),
            Some(enter),
            Easing::Linear,
            600,
            0.5,
            canvas,
        );
        assert_eq!(layers.len(), 2);
        assert!((layers[0].transform.0[2] - (-500.0)).abs() < 1e-3);
        assert!((layers[1].transform.0[2] - 500.0).abs() < 1e-3);

        // Single-sided exit-only (`fade-out`): incoming stays underneath (index 0),
        // outgoing fades out on top (index 1).
        let fade_out = isocast_protocol::built_in_keyframes("fade-out").unwrap();
        let layers = keyframe_transition_layers(
            None,
            None,
            Some(fade_out),
            None,
            Easing::Linear,
            400,
            0.25,
            canvas,
        );
        assert_eq!(layers[0].opacity, 1.0);
        assert!((layers[1].opacity - 0.75).abs() < 1e-5);
    }

    #[test]
    fn move_unmatched_items_honor_enter_and_exit_animations() {
        let exit_anim: isocast_protocol::Animation = serde_json::from_value(serde_json::json!({
            "keyframes": "slide-out-left",
            "duration_ms": 600,
            "easing": "linear"
        }))
        .unwrap();
        let enter_anim: isocast_protocol::Animation = serde_json::from_value(serde_json::json!({
            "keyframes": "slide-in-right",
            "duration_ms": 600,
            "easing": "linear"
        }))
        .unwrap();
        let sets = HashMap::new();
        let compiled_exit = CompiledAnim::compile(&exit_anim, [100.0, 100.0], &sets).unwrap();
        let compiled_enter = CompiledAnim::compile(&enter_anim, [100.0, 100.0], &sets).unwrap();

        let before = vec![
            MoveEntry {
                identity: id("leaving"),
                layer: layer(100.0, 0.0, 100.0, 0.0, 1.0),
                anim: Some(compiled_exit),
            },
            MoveEntry {
                identity: id("shared"),
                layer: layer(0.0, 0.0, 100.0, 0.0, 1.0),
                anim: None,
            },
        ];
        let after = vec![
            MoveEntry {
                identity: id("arriving"),
                layer: layer(200.0, 0.0, 100.0, 0.0, 1.0),
                anim: Some(compiled_enter),
            },
            MoveEntry {
                identity: id("shared"),
                layer: layer(300.0, 0.0, 100.0, 0.0, 1.0),
                anim: None,
            },
        ];
        let out = moved_with_anims(before, after, 0.5, 0.5, 600);
        assert_eq!(out.len(), 3);
        // `leaving`: slid -50 px left (from x=100 to x=50), opacity stayed 1.0!
        assert!(
            (out[0].transform.0[2] - 50.0).abs() < 1e-3,
            "{:?}",
            out[0].transform
        );
        assert_eq!(out[0].opacity, 1.0);
        // `arriving`: slid from +100 px right, at 0.5 is at x=250, opacity stayed 1.0!
        assert!(
            (out[1].transform.0[2] - 250.0).abs() < 1e-3,
            "{:?}",
            out[1].transform
        );
        assert_eq!(out[1].opacity, 1.0);
        // `shared`: matched item moved halfway (0 -> 300 => 150).
        assert!(
            (out[2].transform.0[2] - 150.0).abs() < 1e-3,
            "{:?}",
            out[2].transform
        );
    }
    #[test]
    fn interruptible_abc_move_preserves_position_and_spring_velocity() {
        let mut tracker = MoveTracker::default();
        let t0 = crate::Time::from_nanos(1_000_000_000);
        let spring = Easing::Spring {
            stiffness: 180.0,
            damping: 18.0,
            mass: 1.0,
        };
        let entry = |x: f32| {
            vec![MoveEntry {
                identity: id("card"),
                layer: layer(x, 0.0, 100.0, 0.0, 1.0),
                anim: None,
            }]
        };
        let spec_ab = MoveSpec {
            began: t0,
            duration_ms: 1000,
            easing: spring,
            stagger_ms: 0,
            freeze_before: false,
        };
        // Step A (x=0) -> B (x=400) up to t = 100 ms.
        let t_int = t0 + std::time::Duration::from_millis(100);
        let _ = tracker.evaluate(spec_ab, t_int, entry(0.0), entry(400.0));
        let (pose_before, vel_before) = tracker.sample_item(&id("card"), t_int).unwrap();
        assert!(
            vel_before.center[0] > 500.0,
            "should be moving fast toward B: v={}",
            vel_before.center[0]
        );

        // Interrupt mid-flight at t_int -> switch to C (x=0)!
        let spec_bc = MoveSpec {
            began: t_int,
            duration_ms: 1000,
            easing: spring,
            stagger_ms: 0,
            freeze_before: false,
        };
        let out_at_int = tracker.evaluate(spec_bc, t_int, entry(400.0), entry(0.0));
        let (pose_after, vel_after) = tracker.sample_item(&id("card"), t_int).unwrap();
        // Exact C1 continuity: zero position jump AND zero velocity jump at t_int!
        assert!(
            (pose_after.center[0] - pose_before.center[0]).abs() < 1e-3,
            "pos jump: {} vs {}",
            pose_after.center[0],
            pose_before.center[0]
        );
        assert!(
            (vel_after.center[0] - vel_before.center[0]).abs() < 1e-2,
            "vel jump: {} vs {}",
            vel_after.center[0],
            vel_before.center[0]
        );
        let rendered_cx = Placement::of(out_at_int[0].transform, out_at_int[0].size).center[0];
        assert!((rendered_cx - pose_before.center[0]).abs() < 1e-3);

        // One frame later, inherited +x velocity carries it smoothly forward before reversing to C.
        let t_next = t_int.add_ticks(1, 60);
        let out_next = tracker.evaluate(spec_bc, t_next, entry(400.0), entry(0.0));
        let next_cx = Placement::of(out_next[0].transform, out_next[0].size).center[0];
        assert!(
            next_cx > pose_before.center[0],
            "momentum carries briefly toward B before curving to C: {next_cx} vs {}",
            pose_before.center[0]
        );

        // Non-spring A -> B -> C retargeting also starts from live on-screen pose without jumping.
        tracker.clear();
        let ease_ab = MoveSpec {
            began: t0,
            duration_ms: 600,
            easing: Easing::EaseInOut,
            stagger_ms: 0,
            freeze_before: false,
        };
        let t_half = t0 + std::time::Duration::from_millis(300);
        let out_half = tracker.evaluate(ease_ab, t_half, entry(0.0), entry(400.0));
        let cx_half = Placement::of(out_half[0].transform, out_half[0].size).center[0];
        assert!(
            (cx_half - 250.0).abs() < 1e-2,
            "center halfway is 250: {cx_half}"
        );

        let ease_bc = MoveSpec {
            began: t_half,
            duration_ms: 600,
            easing: Easing::EaseInOut,
            stagger_ms: 0,
            freeze_before: false,
        };
        let out_retarget = tracker.evaluate(ease_bc, t_half, entry(400.0), entry(100.0));
        let cx_retarget = Placement::of(out_retarget[0].transform, out_retarget[0].size).center[0];
        assert!(
            (cx_retarget - cx_half).abs() < 1e-3,
            "non-spring interrupt must not snap to B: {cx_retarget} vs {cx_half}"
        );
    }

    #[test]
    fn move_stagger_cascades_deterministically_and_clamps_inside_duration() {
        // Exact offsets when (N-1)*stagger fits inside duration_ms.
        let dur = 600_000_000i64;
        assert_eq!(stagger_window(0, 3, dur, 100), (0, 400_000_000));
        assert_eq!(stagger_window(1, 3, dur, 100), (100_000_000, 400_000_000));
        assert_eq!(stagger_window(2, 3, dur, 100), (200_000_000, 400_000_000));

        // Overflow clamp: 10 items * 200ms > 600ms => every item stays inside dur with >= 17ms.
        let mut prev_delay = -1;
        for i in 0..10 {
            let (delay, item_dur) = stagger_window(i, 10, dur, 200);
            assert!(delay > prev_delay, "strictly increasing delay at {i}");
            assert!(
                item_dur >= 17_000_000,
                "at least ~1 tick at 60fps: {item_dur}"
            );
            assert!(delay + item_dur <= dur, "clamped inside duration");
            prev_delay = delay;
        }

        // End-to-end MoveTracker cascade with 3 matched items (x: 0 -> 200).
        let mut tracker = MoveTracker::default();
        let t0 = crate::Time::from_nanos(1_000_000_000);
        let mk = |x: f32| {
            ["a", "b", "c"]
                .into_iter()
                .map(|k| MoveEntry {
                    identity: id(k),
                    layer: layer(x, 0.0, 100.0, 0.0, 1.0),
                    anim: None,
                })
                .collect::<Vec<_>>()
        };
        let spec = MoveSpec {
            began: t0,
            duration_ms: 600,
            easing: Easing::Linear,
            stagger_ms: 100,
            freeze_before: false,
        };
        // At 150ms: item 0 is at 150/400=75px, item 1 is at 50/400=25px, item 2 hasn't started (0px).
        let out = tracker.evaluate(
            spec,
            t0 + std::time::Duration::from_millis(150),
            mk(0.0),
            mk(200.0),
        );
        let xs: Vec<f32> = out.iter().map(|l| l.transform.0[2]).collect();
        assert!((xs[0] - 75.0).abs() < 1e-2, "{xs:?}");
        assert!((xs[1] - 25.0).abs() < 1e-2, "{xs:?}");
        assert!(xs[2].abs() < 1e-2, "{xs:?}");
    }

    #[test]
    fn freeze_before_holds_outgoing_frame_and_pose_while_incoming_runs_live() {
        let mut gate = FreezeGate::default();
        let t0 = crate::Time::from_nanos(1_000_000_000);
        // First tick captures outgoing canvas; subsequent ticks reuse it.
        assert!(gate.should_render_before(0, t0, true));
        assert!(!gate.should_render_before(0, t0, true));
        assert!(!gate.should_render_before(0, t0, true));
        // A new transition captures fresh outgoing canvas.
        let t1 = t0 + std::time::Duration::from_secs(1);
        assert!(gate.should_render_before(0, t1, true));
        assert!(!gate.should_render_before(0, t1, true));
        // Without freeze_before, outgoing renders every tick.
        assert!(gate.should_render_before(0, t1, false));
        assert!(gate.should_render_before(0, t1, false));

        // MoveTracker with freeze_before holds outgoing pose captured at t0 even if
        // `before` moves on later ticks, while `after` tracks live changes.
        let mut tracker = MoveTracker::default();
        let spec = MoveSpec {
            began: t0,
            duration_ms: 400,
            easing: Easing::Linear,
            stagger_ms: 0,
            freeze_before: true,
        };
        let entry = |x: f32| {
            vec![MoveEntry {
                identity: id("a"),
                layer: layer(x, 0.0, 100.0, 0.0, 1.0),
                anim: None,
            }]
        };
        // Tick 0: before=0, after=200.
        let _ = tracker.evaluate(spec, t0, entry(0.0), entry(200.0));
        // Halfway (200ms): before moved to 999 (must be ignored!), after moved live to 300!
        // Expected x = midpoint(frozen 0.0, live 300.0) = 150.0.
        let mid = tracker.evaluate(
            spec,
            t0 + std::time::Duration::from_millis(200),
            entry(999.0),
            entry(300.0),
        );
        assert!(
            (mid[0].transform.0[2] - 150.0).abs() < 1e-2,
            "got x={}, expected 150.0 (frozen before=0, live after=300)",
            mid[0].transform.0[2]
        );

        // Clearing FreezeGate (on completion or interruption) releases its lock so
        // the next transition captures fresh outgoing pixels even at the same tick.
        gate.clear();
        assert!(gate.should_render_before(0, t1, true));
        assert!(!gate.should_render_before(0, t1, true));
        // Interrupting with a new transition time re-captures cleanly.
        let t2 = t1 + std::time::Duration::from_millis(120);
        assert!(gate.should_render_before(0, t2, true));
        assert!(!gate.should_render_before(0, t2, true));
    }

    #[test]
    fn interruptible_aba_reversal_preserves_matched_and_unmatched_velocity_continuity() {
        let mut tracker = MoveTracker::default();
        let t0 = crate::Time::from_nanos(1_000_000_000);
        let spring = Easing::Spring {
            stiffness: 180.0,
            damping: 18.0,
            mass: 1.0,
        };
        let scene_a = || {
            vec![
                MoveEntry {
                    identity: id("shared"),
                    layer: layer(0.0, 0.0, 100.0, 0.0, 1.0),
                    anim: None,
                },
                MoveEntry {
                    identity: id("only_a"),
                    layer: layer(10.0, 200.0, 80.0, 0.0, 1.0),
                    anim: None,
                },
            ]
        };
        let scene_b = || {
            vec![
                MoveEntry {
                    identity: id("shared"),
                    layer: layer(400.0, 0.0, 100.0, 0.0, 1.0),
                    anim: None,
                },
                MoveEntry {
                    identity: id("only_b"),
                    layer: layer(300.0, 200.0, 80.0, 0.0, 1.0),
                    anim: None,
                },
            ]
        };
        let spec_ab = MoveSpec {
            began: t0,
            duration_ms: 1000,
            easing: spring,
            stagger_ms: 0,
            freeze_before: false,
        };
        let t_rev = t0 + std::time::Duration::from_millis(100);
        let _ = tracker.evaluate(spec_ab, t_rev, scene_a(), scene_b());
        let (shared_p0, shared_v0) = tracker.sample_item(&id("shared"), t_rev).unwrap();
        let (only_a_p0, only_a_v0) = tracker.sample_item(&id("only_a"), t_rev).unwrap();
        let (only_b_p0, only_b_v0) = tracker.sample_item(&id("only_b"), t_rev).unwrap();
        assert!(shared_v0.center[0] > 500.0);
        assert!(only_a_p0.opacity > 0.1 && only_a_p0.opacity < 0.9 && only_a_v0.opacity < -0.5);
        assert!(only_b_p0.opacity > 0.1 && only_b_p0.opacity < 0.9 && only_b_v0.opacity > 0.5);

        // Reverse B -> A mid-flight at t_rev!
        let spec_ba = MoveSpec {
            began: t_rev,
            duration_ms: 1000,
            easing: spring,
            stagger_ms: 0,
            freeze_before: false,
        };
        let _ = tracker.evaluate(spec_ba, t_rev, scene_b(), scene_a());
        let (shared_p1, shared_v1) = tracker.sample_item(&id("shared"), t_rev).unwrap();
        let (only_a_p1, only_a_v1) = tracker.sample_item(&id("only_a"), t_rev).unwrap();
        let (only_b_p1, only_b_v1) = tracker.sample_item(&id("only_b"), t_rev).unwrap();

        // Exact C1 continuity on matched item AND both unmatched items!
        assert!((shared_p1.center[0] - shared_p0.center[0]).abs() < 1e-3);
        assert!((shared_v1.center[0] - shared_v0.center[0]).abs() < 1e-2);
        assert!((only_a_p1.opacity - only_a_p0.opacity).abs() < 1e-3);
        assert!((only_a_v1.opacity - only_a_v0.opacity).abs() < 1e-2);
        assert!((only_b_p1.opacity - only_b_p0.opacity).abs() < 1e-3);
        assert!((only_b_v1.opacity - only_b_v0.opacity).abs() < 1e-2);

        // One frame later, shared carries briefly toward B before returning to A;
        // settled at t_rev + 1s, shared is back near x=0, only_a near 1.0, only_b near 0.0.
        let t_next = t_rev.add_ticks(1, 60);
        let out_next = tracker.evaluate(spec_ba, t_next, scene_b(), scene_a());
        let shared_next_cx = Placement::of(out_next[0].transform, out_next[0].size).center[0];
        assert!(shared_next_cx > shared_p0.center[0]);

        let t_end = t_rev + std::time::Duration::from_millis(1000);
        let out_end = tracker.evaluate(spec_ba, t_end, scene_b(), scene_a());
        let shared_end_cx = Placement::of(out_end[0].transform, out_end[0].size).center[0];
        assert!(
            (shared_end_cx - 50.0).abs() < 2.0,
            "shared returned to A: {shared_end_cx}"
        );
        let only_a_end = out_end
            .iter()
            .find(|l| (l.transform.0[2] - 10.0).abs() < 1.0)
            .unwrap();
        let only_b_end = out_end
            .iter()
            .find(|l| (l.transform.0[2] - 300.0).abs() < 1.0)
            .unwrap();
        assert!(
            only_a_end.opacity > 0.98,
            "only_a recovered: {}",
            only_a_end.opacity
        );
        assert!(
            only_b_end.opacity < 0.02,
            "only_b faded out: {}",
            only_b_end.opacity
        );
    }

    #[test]
    fn unwrap_angle_and_extreme_move_interrupt_stay_finite_without_hanging() {
        use std::f32::consts::{PI, TAU};
        assert_eq!(unwrap_angle(0.0, 0.5), 0.5);
        assert_eq!(unwrap_angle(0.0, PI), PI);
        assert_eq!(unwrap_angle(0.0, -PI), -PI);
        assert!((unwrap_angle(0.1, 0.1 + 3.0 * TAU + 0.2) - 0.3).abs() < 1e-5);
        assert!((unwrap_angle(0.1, 0.1 - 3.0 * TAU - 0.2) + 0.1).abs() < 1e-5);
        for extreme in [1e9_f32, -1e9, f32::MAX, f32::MIN] {
            let wrapped = unwrap_angle(0.0, extreme);
            assert!(
                wrapped.is_finite() && (-PI..=PI).contains(&wrapped),
                "{extreme}: {wrapped}"
            );
            assert!(unwrap_angle(extreme, 0.0).is_finite(), "{extreme}");
        }
        assert!(unwrap_angle(-f32::MAX, f32::MAX).is_finite());
        assert!((-PI..=PI).contains(&wrap_angle(1e38)));
        assert_eq!(wrap_angle(f32::NAN), 0.0);
        assert_eq!(unwrap_angle(f32::INFINITY, 1.0), 1.0);
        assert_eq!(unwrap_angle(f32::NEG_INFINITY, -1.0), -1.0);
        assert_eq!(unwrap_angle(f32::NAN, 0.25), 0.25);
        assert_eq!(unwrap_angle(0.25, f32::NAN), 0.25);
        assert_eq!(unwrap_angle(0.25, f32::INFINITY), 0.25);
        assert_eq!(unwrap_angle(f32::NAN, f32::NAN), 0.0);

        for y in [1e9_f32, 1e38] {
            let mut tracker = MoveTracker::default();
            let t0 = crate::Time::from_nanos(1_000_000_000);
            let t_mid = t0 + std::time::Duration::from_millis(500);
            let t_after = t_mid + std::time::Duration::from_millis(250);
            let easing = Easing::CubicBezier([0.5, y, 0.5, y]);
            let scene_a = || {
                vec![MoveEntry {
                    identity: id("shared"),
                    layer: layer(0.0, 0.0, 100.0, 0.0, 1.0),
                    anim: None,
                }]
            };
            let scene_b = || {
                vec![MoveEntry {
                    identity: id("shared"),
                    layer: layer(0.0, 0.0, 100.0, 90.0, 1.0),
                    anim: None,
                }]
            };
            let spec_ab = MoveSpec {
                began: t0,
                duration_ms: 1000,
                easing,
                stagger_ms: 0,
                freeze_before: false,
            };
            let spec_ba = MoveSpec {
                began: t_mid,
                duration_ms: 1000,
                easing,
                stagger_ms: 0,
                freeze_before: false,
            };
            let _ = tracker.evaluate(spec_ab, t_mid, scene_a(), scene_b());
            let _ = tracker.evaluate(spec_ba, t_mid, scene_b(), scene_a());
            let out = tracker.evaluate(spec_ba, t_after, scene_b(), scene_a());
            assert!(out[0].transform.0.iter().all(|v| v.is_finite()), "y={y}");
            let (pose, vel) = tracker.sample_item(&id("shared"), t_after).unwrap();
            assert!(pose.angle.is_finite() && vel.angle.is_finite(), "y={y}");
            let t_end = t_mid + std::time::Duration::from_millis(1000);
            let out_end = tracker.evaluate(spec_ba, t_end, scene_b(), scene_a());
            let end_angle = Placement::of(out_end[0].transform, out_end[0].size).angle;
            assert!(end_angle.abs() < 1e-5, "y={y}: {end_angle}");
        }
    }
}
