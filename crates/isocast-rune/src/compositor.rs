//! Shared previews occupy ordinary slots in Rune's painter stream, including
//! inside isolated layers. The canvas owns fitting and paints its guides above us.

#[cfg(windows)]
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
    #[cfg(windows)]
    video: gpu::Video,
}

impl rune::Compositor<crate::App> for VideoCompositor {
    fn render(&mut self, frame: &mut rune::Frame<'_, crate::App>) {
        #[cfg(windows)]
        if self.video.render(frame) {
            return;
        }
        frame.draw_ui();
    }

    fn draws_own(&self) -> bool {
        #[cfg(windows)]
        {
            self.video.visible()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn release_gpu(&mut self) {
        #[cfg(windows)]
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
    let adapter = if crate::engine::is_local() {
        daemon_adapter(&instance).map_or_else(|| shared::local_adapter(&instance), Ok)?
    } else {
        // Remote: let the window open with this machine's adapter.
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

/// Ask an already-running local daemon for its DX12 adapter LUID without
/// launching it or blocking on a version handoff. Any error, absence or
/// timeout falls back to `shared::local_adapter` so the window still opens;
/// a later shared preview still verifies the LUID at texture import.
#[cfg(windows)]
fn daemon_adapter(instance: &rune::wgpu::Instance) -> Option<rune::wgpu::Adapter> {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(2);
    let (tx, rx) = mpsc::channel();
    let deadline = Instant::now() + TIMEOUT;
    std::thread::Builder::new()
        .name("preview gpu probe".into())
        .spawn(move || {
            let result = isocast_client::Client::connect_local().and_then(|client| {
                let Some(mut client) = client else {
                    return Ok(None);
                };
                let value = client.call_value_until("gpu_adapter", None, deadline)?;
                let luid: Option<(u32, i32)> = serde_json::from_value(value)?;
                Ok(luid)
            });
            let _ = tx.send(result);
        })
        .ok()?;
    let luid = match rx.recv_timeout(TIMEOUT) {
        Ok(Ok(Some(luid))) => luid,
        Ok(Ok(None)) => return None,
        Ok(Err(error)) => {
            isocast_diagnostics::diagnostic!(
                "warn";
                "could not query daemon GPU adapter, using local adapter: {error:#}"
            );
            return None;
        }
        Err(_) => {
            isocast_diagnostics::diagnostic!(
                "warn";
                "timed out querying daemon GPU adapter, using local adapter"
            );
            return None;
        }
    };
    match isocast_client::shared::adapter_for_luid(instance, luid) {
        Ok(adapter) => Some(adapter),
        Err(error) => {
            isocast_diagnostics::diagnostic!(
                "warn";
                "daemon GPU adapter unavailable, using local adapter: {error:#}"
            );
            None
        }
    }
}
