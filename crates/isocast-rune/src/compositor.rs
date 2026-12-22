//! Shared previews occupy ordinary slots in Rune's painter stream, including
//! inside isolated layers. The canvas owns fitting and paints its guides above us.

#[cfg(any(target_os = "macos", windows))]
mod gpu;

/// The caller has already sized the monitor to the picture's aspect ratio.
/// `fresh` draws this slot again for each new picture: the window around it
/// stays as it is, and building that 60 times a second took most of a frame
/// with a few hundred sources.
pub fn picture(mark: u32, fresh: &rune::LiveRev) -> rune::El {
    rune::effect(mark)
        .w_full()
        .h_full()
        .shape_with_live(fresh, |_, _, shape| shape)
}

#[derive(Default)]
pub struct VideoCompositor {
    #[cfg(any(target_os = "macos", windows))]
    video: gpu::Video,
}

impl rune::Compositor<crate::App> for VideoCompositor {
    fn render(&mut self, frame: &mut rune::Frame<'_, crate::App>) {
        #[cfg(any(target_os = "macos", windows))]
        if self.video.render(frame) {
            return;
        }
        frame.draw_ui();
    }

    fn draws_own(&self) -> bool {
        #[cfg(any(target_os = "macos", windows))]
        {
            self.video.visible()
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            false
        }
    }

    fn release_gpu(&mut self) {
        #[cfg(any(target_os = "macos", windows))]
        self.video.release();
    }

    fn partial_frames(&self) -> bool {
        // Keep Rune's ordinary dirty rectangles when there is no video.
        // We never call effects_unchanged: new pixels can reuse the same slot.
        true
    }
}

/// Call after selecting the engine and pass this GPU to `rune::App::with_gpu`
/// before opening any streams. Windows records the release queue at receipt,
/// so registering it on the first draw of a picture would be too late.
#[cfg(windows)]
pub fn windows_gpu() -> anyhow::Result<rune::Gpu> {
    use isocast_client::shared;
    use rune::wgpu;
    use std::task::{Context, Poll, Waker};

    // Keep Rune's DX12 presentation system and shader compiler, but match
    // the daemon's actual adapter LUID, not the display's preferred adapter.
    let instance = rune::Gpu::instance();
    let adapter = if crate::engine::is_local()
        && let Ok(mut client) = crate::daemon::connect()
    {
        shared::adapter(&mut client, &instance)?
    } else {
        // Remote or disconnected: let the window open. A later local
        // connection still has to pass the LUID check at texture import.
        shared::local_adapter(&instance)?
    };
    let limits = adapter.limits();
    let descriptor = wgpu::DeviceDescriptor {
        label: Some("Isocast preview and UI"),
        required_features: adapter.features()
            & (wgpu::Features::DUAL_SOURCE_BLENDING
                | wgpu::Features::PASSTHROUGH_SHADERS
                | wgpu::Features::TEXTURE_COMPRESSION_BC),
        required_limits: wgpu::Limits {
            // Match Rune's bound on DX12's eagerly allocated descriptor heap.
            max_non_sampler_bindings: 16_384.min(limits.max_non_sampler_bindings),
            ..wgpu::Limits::default()
                .using_resolution(limits.clone())
                .using_alignment(limits.clone())
                .or_worse_values_from(&limits)
        },
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    };
    // Native DX12 device requests complete synchronously.
    let (device, queue) = {
        let mut request = std::pin::pin!(adapter.request_device(&descriptor));
        let Poll::Ready(result) = request
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            anyhow::bail!("DX12 device creation did not complete synchronously");
        };
        result?
    };
    let gpu =
        rune::Gpu::try_from_wgpu(instance, adapter, device, queue).map_err(anyhow::Error::msg)?;
    shared::register_gpu(&gpu.device, &gpu.queue)?;
    Ok(gpu)
}
