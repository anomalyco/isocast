//! A camera is an independent, bounded output. Its worker never blocks a
//! compositor, recording or stream. There is no work while it is off.
use super::Lock as Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use super::program::{Compositor, Feed};
use super::scenes::ProgramScenes;
use crate::cover::{CameraCover, Cover, CoverOutput};
use crate::gpu::{FrameImporter, Gpu, InFlight, PendingFrame};
use crate::pacing::Wake;
use crate::render::{Layer, Renderer};
use crate::{FramePool, Platform, Time};
use anyhow::Result;
use isocast_protocol::virtual_camera::{VirtualCameraState, VirtualCameraStatus};

/// The native sink must enqueue without waiting for a camera application.
/// False means its bounded queue is full. It retains accepted frames until
/// consumers finish; Drop disconnects the producer, restoring the card.
pub trait CameraSink<F>: Send {
    /// Release native video resources, not the reader endpoint/last CPU frame.
    fn retire_video(&mut self) {}
    fn send(&mut self, frame: &F, pts: Time) -> Result<bool>;
    /// Can fit an already-composited canvas to the negotiated output size
    /// itself, without a second compositor draw. Raw sources still need one.
    fn fits_canvas(&self) -> bool {
        false
    }
    /// Re-send only an already delivered, converted frame. No input/GPU work.
    fn repeat_last(&mut self) -> Result<bool> {
        Ok(false)
    }
    /// Drop any retained or deferred frame so a new reader or `repeat_last`
    /// cannot observe a pre-cover picture. Sequence numbers stay monotonic.
    fn clear_last(&mut self) {}
    /// Attach the shared cover gate before the first `send` so sinks with
    /// their own reader threads can gate writes with `CoverOutput::begin`.
    fn set_cover(&mut self, _cover: Arc<Cover>) {}
    /// Send a frame tagged with the `Cover::times` generation sampled before
    /// its cover check. Sinks with asynchronous readers override this to drop
    /// frames invalidated before or during delivery.
    fn send_with_cover(&mut self, frame: &F, pts: Time, _generation: u64) -> Result<bool> {
        self.send(frame, pts)
    }
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
    fn transport(&self) -> &'static str {
        "cmio-iosurface"
    }
    /// Human-readable destination from the opened device, if available.
    fn destination(&self) -> Option<&str> {
        None
    }
}

pub(super) enum Input<F> {
    Frame(F, Time),
    /// Hold this cut's cover, or black, until the screen is current.
    NoScreen,
    /// A covered program frame, and `Cover::times` when it was taken.
    Covered(F, Time, u64),
    Scene(Arc<ProgramScenes<F>>, String),
}

impl<F> Input<F> {
    pub(super) fn covered(
        gate: &Cover,
        generation: u64,
        covered_from: &AtomicI64,
        frame: F,
        time: Time,
    ) -> Option<Self> {
        // The slot is shared with live program. Off can let a private
        // picture satisfy the old lower bound without changing times().
        // Check the compositor's bound again as well as the gate.
        (time.as_nanos() >= covered_from.load(Ordering::SeqCst) && current_cover(gate, generation))
            .then_some(Self::Covered(frame, time, generation))
    }
}

pub type OnCameraChange = Arc<dyn Fn(VirtualCameraStatus) + Send + Sync>;

pub struct VirtualCamera {
    status: Arc<Mutex<VirtualCameraStatus>>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    timed_out: AtomicBool,
}

impl VirtualCamera {
    pub fn status(&self) -> VirtualCameraStatus {
        self.status.lock().clone()
    }
    pub fn finished(&self) -> bool {
        self.thread
            .lock()
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }

    pub fn wait_ready(&self) -> VirtualCameraStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while self.status().state == VirtualCameraState::Starting {
            if std::time::Instant::now() >= deadline {
                let mut status = self.status.lock();
                if status.state == VirtualCameraState::Starting {
                    self.stop.store(true, Ordering::Release);
                    self.timed_out.store(true, Ordering::Release);
                    status.state = VirtualCameraState::Failed;
                    status.last_error = Some("virtual_camera: startup exceeded 3 seconds".into());
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.status()
    }

    fn fail_timeout(&self, message: &str) {
        self.timed_out.store(true, Ordering::Release);
        let mut status = self.status.lock();
        status.state = VirtualCameraState::Failed;
        status.last_error = Some(message.into());
    }

    /// Bounded even if a GPU driver fails to return. Keep the unfinished
    /// handle in the controller, refusing another worker until it finishes.
    pub fn stop(&self) -> VirtualCameraStatus {
        self.stop.store(true, Ordering::Release);
        {
            let mut status = self.status.lock();
            if matches!(
                status.state,
                VirtualCameraState::Starting | VirtualCameraState::Running
            ) {
                status.state = VirtualCameraState::Stopping;
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !self.finished() && !self.timed_out.load(Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                self.fail_timeout("virtual_camera: worker stop exceeded 3 seconds; restart is refused until it exits");
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let finished = if self.finished() {
            self.thread.lock().take()
        } else {
            None
        };
        if let Some(thread) = finished {
            let _ = thread.join(); // Already finished; no unbounded join.
        }
        self.status()
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether a camera showing `target` times its pictures by its own clock (a
/// source's and a scene's) rather than by their canvas's, which is a moment
/// behind. It keeps to one of them as it is covered and uncovered: a picture
/// timed before the last is refused by applications, and ends the camera.
pub(super) fn own_clock<P: Platform>(target: isocast_protocol::virtual_camera::Target) -> bool {
    use isocast_protocol::virtual_camera::Target;
    target == Target::Source || (target == Target::Scene && !P::CAMERA_IS_MONITOR)
}

pub(super) fn start<P: Platform>(
    platform: &P,
    clocks: Arc<crate::pacing::Clocks>,
    mut status: VirtualCameraStatus,
    (cover, camera): (Arc<Cover>, Arc<CameraCover>),
    input: impl Fn(Time, u32) -> Result<Option<Input<P::Frame>>> + Send + 'static,
    on_change: OnCameraChange,
) -> Result<VirtualCamera> {
    // All native/GPU setup and destruction belong to the worker, never to
    // the daemon's state lock. Running is announced only after setup succeeds.
    status.state = VirtualCameraState::Starting;
    let status = Arc::new(Mutex::new(status));
    let stop = Arc::new(AtomicBool::new(false));
    let platform = platform.clone();
    let thread = std::thread::Builder::new()
        .name("virtual camera".into())
        .spawn({
            let status = status.clone();
            let stop = stop.clone();
            move || {
                if !P::CAMERA_IS_MONITOR {
                    platform.real_time_thread();
                }
                on_change(status.lock().clone());
                let running = Running::new(camera.clone());
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        let initial = status.lock().clone();
                        let mut sink = platform.virtual_camera_sink(
                            initial.width,
                            initial.height,
                            initial.fps,
                        )?;
                        sink.set_cover(cover.clone());
                        let cover_output = cover.output("the virtual camera", None);
                        let size = (initial.width, initial.height);
                        // Don't compile GPU pipelines at start on a governed camera:
                        // a held camera and a matching program canvas need no draw.
                        let draw = (!P::CAMERA_IS_MONITOR)
                            .then(|| Draw::new(&platform, size))
                            .transpose()?;
                        let started = {
                            let mut status = status.lock();
                            if stop.load(Ordering::Acquire)
                                || status.state != VirtualCameraState::Starting
                            {
                                return Ok(());
                            }
                            status.transport = sink.transport().into();
                            status.destination = sink.destination().map(str::to_owned);
                            status.state = VirtualCameraState::Running;
                            status.clone()
                        };
                        on_change(started);
                        // At most three scene draws and three camera draws
                        // in flight. Both wake this worker as soon as ready.
                        let (completed, ready) = sync_channel(6);
                        let mut output = Output {
                            draw,
                            sink,
                            completed,
                            ready,
                            size,
                            cover,
                            cover_output,
                            camera,
                            last_sent: None,
                            sink_has_last: false,
                        };
                        let result = loop {
                            let result = isocast_diagnostics::contain("camera GPU draw", || {
                                run(
                                    &platform,
                                    &clocks,
                                    &status,
                                    &stop,
                                    &input,
                                    &mut output,
                                    &on_change,
                                )
                            })
                            .map_err(anyhow::Error::msg)
                            .and_then(|r| r);
                            if platform.reconnect_live_video()
                                && (matches!(result, Ok(true))
                                    || platform.recording_device_failed())
                            {
                                output.draw = None;
                                (output.completed, output.ready) = sync_channel(6);
                                output.clear_if_stale();
                                output.sink.retire_video();
                                while platform.retiring_video() && !stop.load(Ordering::Acquire) {
                                    repeat(&status, &mut output)?;
                                    std::thread::sleep(Duration::from_secs(1) / initial.fps.max(1));
                                }
                                if !stop.load(Ordering::Acquire) {
                                    continue;
                                }
                            }
                            break result.map(|_| ());
                        };
                        let closed = output.sink.close();
                        result.and(closed)
                        // Output destruction, including bounded native close, is here.
                    }))
                    .unwrap_or_else(|_| {
                        Err(anyhow::anyhow!("virtual_camera: output worker panicked"))
                    });
                drop(running);
                let final_status = {
                    let mut status = status.lock();
                    status.governor_fps = None;
                    match result {
                        _ if status.state == VirtualCameraState::Failed => {}
                        Ok(()) => status.state = VirtualCameraState::Stopped,
                        Err(error) => {
                            status.state = VirtualCameraState::Failed;
                            status.last_error = Some(format!("{error:#}"));
                        }
                    }
                    status.clone()
                };
                on_change(final_status);
            }
        })?;
    Ok(VirtualCamera {
        status,
        stop,
        thread: Mutex::new(Some(thread)),
        timed_out: AtomicBool::new(false),
    })
}

/// The camera is taking frames, for [`Engine::wait_covered`]; not once its
/// worker ends, however it does.
///
/// [`Engine::wait_covered`]: super::Engine::wait_covered
struct Running(Arc<CameraCover>);

impl Running {
    fn new(camera: Arc<CameraCover>) -> Self {
        camera.shown.store(0, Ordering::SeqCst);
        camera.running.store(true, Ordering::SeqCst);
        Self(camera)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

struct Output<P: Platform> {
    draw: Option<Draw<P>>,
    sink: Box<dyn CameraSink<P::Frame>>,
    completed: SyncSender<Ready<P::Frame>>,
    ready: Receiver<Ready<P::Frame>>,
    size: (u32, u32),
    cover: Arc<Cover>,
    cover_output: CoverOutput,
    camera: Arc<CameraCover>,
    last_sent: Option<(Time, Option<u64>)>,
    sink_has_last: bool,
}

impl<P: Platform> Output<P> {
    /// The cover is on without a covered picture sent yet, or the last sent
    /// picture was invalidated by a cover toggle (including a quick on/off):
    /// nothing stale may be repeated.
    fn hiding(&self) -> bool {
        (self.cover.is_on() && self.camera.shown.load(Ordering::SeqCst) < self.cover.times())
            || (self.last_sent.is_some() && !can_repeat(&self.cover, self.last_sent))
    }

    /// Clear the sink's retained picture once when Cover invalidates it, while
    /// keeping `last_sent` so `hiding()` stays true until a fresh frame lands.
    fn clear_if_stale(&mut self) {
        clear_stale_last(
            &self.cover,
            self.last_sent,
            &mut self.sink_has_last,
            self.sink.as_mut(),
        );
    }
}

fn clear_stale_last<F>(
    cover: &Cover,
    last_sent: Option<(Time, Option<u64>)>,
    sink_has_last: &mut bool,
    sink: &mut dyn CameraSink<F>,
) {
    if *sink_has_last && !can_repeat(cover, last_sent) {
        sink.clear_last();
        *sink_has_last = false;
    }
}

struct Draw<P: Platform> {
    gpu: Gpu,
    renderer: Renderer,
    importer: P::Importer,
    pool: P::FramePool,
    in_flight: InFlight,
}

impl<P: Platform> Draw<P> {
    fn new(platform: &P, (width, height): (u32, u32)) -> Result<Self> {
        let gpu = Gpu::for_platform(platform)?;
        Ok(Self {
            renderer: Renderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm),
            importer: platform.frame_importer(&gpu)?,
            pool: platform.frame_pool(width, height)?,
            gpu,
            in_flight: InFlight::default(),
        })
    }
}

enum Ready<F> {
    Scene(F, Time),
    /// Whether it is a covered picture (see [`Input::Covered`]).
    Camera(F, Time, Option<u64>),
}

fn run<P: Platform>(
    platform: &P,
    clocks: &crate::pacing::Clocks,
    status: &Arc<Mutex<VirtualCameraStatus>>,
    stop: &AtomicBool,
    input: &impl Fn(Time, u32) -> Result<Option<Input<P::Frame>>>,
    output: &mut Output<P>,
    on_change: &OnCameraChange,
) -> Result<bool> {
    let initial = status.lock().clone();
    let fps = initial.fps;
    let period = Duration::from_secs(1) / fps;
    let mut clock = clocks.start("virtual_camera".into(), period);
    let mut scene: Option<(Compositor<P>, u64, (u32, u32))> = None;
    let mut last_cover: Option<(P::Frame, u64)> = None;
    // Prepare a named scene's extra compositor before its frame clock starts.
    if !P::CAMERA_IS_MONITOR
        && initial.settings.target == isocast_protocol::virtual_camera::Target::Scene
        && let Some(Input::Scene(scenes, _)) = input(Time::from_nanos(0), fps)?
    {
        let canvas = scenes.compiled.canvas;
        let mut compositor = Compositor::new(platform, canvas)?;
        let version = scenes.version;
        compositor.adopt(scenes, platform.now());
        scene = Some((compositor, version, canvas));
    }
    let epoch = platform.now();
    let mut next = 0;
    let mut after = Time::from_nanos(0);
    let mut latencies = Vec::with_capacity(600);
    let mut limit = None;
    loop {
        output.clear_if_stale();
        if platform.reconnect_live_video() && platform.retiring_video() {
            return Ok(true);
        }
        let tick = epoch.add_ticks(next, fps);
        while let Ok(ready) = output.ready.try_recv() {
            receive(platform, status, output, ready, &mut latencies, fps)?;
        }
        // GPU completions hand frames over while this waits for the tick;
        // the clock still records one truthful wake per tick.
        clock.wait_until(platform, tick, |limit| -> Result<Wake> {
            if stop.load(Ordering::Acquire) {
                return Ok(Wake::Stop);
            }
            match output.ready.recv_timeout(limit) {
                Ok(ready) => {
                    receive(platform, status, output, ready, &mut latencies, fps)?;
                    Ok(Wake::HandOff)
                }
                Err(_) => Ok(Wake::Timeout),
            }
        })?;
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        output.clear_if_stale();
        // Skip overdue ticks, never replay a backlog into the sink.
        let now = platform.now();
        // A paused preview holds its last picture: not one to be hidden.
        let rate = if P::CAMERA_IS_MONITOR && !output.hiding() {
            crate::governor::monitor_fps(fps)
        } else {
            fps
        };
        if now > tick + period * 2 {
            let current = now.ticks_since(epoch, fps).max(0) as u64;
            let mut counters = status.lock();
            if !P::CAMERA_IS_MONITOR || counters.frames_sent > 0 {
                counters.frames_dropped += overdue(next, current, fps, rate);
            }
            next = current;
            continue;
        }
        let n = next;
        next += 1;
        let reduced = (rate < fps).then_some(rate);
        if reduced != limit {
            limit = reduced;
            let snapshot = {
                let mut status = status.lock();
                status.governor_fps = limit;
                status.clone()
            };
            on_change(snapshot);
        }
        // Stay on the existing clock's grid; register no compositor demand for
        // skipped ticks. Keep the negotiated device format even at zero live fps.
        if !due(n, fps, rate) {
            continue;
        }
        if rate == 0 {
            repeat(status, output)?;
            continue;
        }
        let Some(input) = input(after, rate)? else {
            if P::CAMERA_IS_MONITOR {
                // Camera clients consume a fixed cadence. Until there is a
                // first picture we have nothing to send; thereafter a late
                // canvas repeats the last accepted bytes, without readback.
                repeat(status, output)?;
            } else {
                status.lock().frames_dropped += 1;
            }
            continue;
        };
        let (frame, time, covered) = match input {
            Input::NoScreen => {
                // A complete on/off can fall between two camera ticks.
                // Never repeat a frame from an earlier cover in its place.
                let held = last_cover
                    .as_ref()
                    .filter(|(_, times)| *times == output.cover.times())
                    .map(|(frame, _)| frame.clone());
                draw(platform, status, output, held, tick, None)?;
                after = tick;
                continue;
            }
            Input::Covered(frame, time, times) => {
                if !current_cover(&output.cover, times) {
                    continue;
                }
                if initial.settings.target == isocast_protocol::virtual_camera::Target::Source {
                    last_cover = Some((frame.clone(), times));
                }
                (frame, time, Some(times))
            }
            Input::Frame(frame, time) => {
                last_cover = None;
                (frame, time, None)
            }
            Input::Scene(scenes, id) => {
                let canvas = scenes.compiled.canvas;
                if scene.as_ref().is_none_or(|(_, _, size)| *size != canvas) {
                    scene = Some((Compositor::new(platform, canvas)?, 0, canvas));
                }
                let (compositor, version, _) = scene.as_mut().unwrap();
                if scenes.version != *version {
                    *version = scenes.version;
                    compositor.adopt(scenes, now);
                }
                if compositor.follow_cover(&output.cover, now) {
                    continue;
                }
                let selected = super::OnAir {
                    scene: id.into(),
                    from: None,
                };
                let Some((frame, _)) =
                    compositor.draw(Feed::Preview, Some(&selected), now, now, true)?
                else {
                    status.lock().frames_dropped += 1;
                    continue;
                };
                let ready = output.completed.clone();
                let status = status.clone();
                frame.then(move |(rgb, _), _| {
                    if ready.try_send(Ready::Scene(rgb, tick)).is_err() {
                        status.lock().frames_dropped += 1;
                    }
                });
                after = tick;
                continue;
            }
        };
        after = time;
        let pts = if own_clock::<P>(initial.settings.target) {
            tick
        } else {
            time
        };
        if P::CAMERA_IS_MONITOR
            && (platform.frame_size(&frame) == output.size || output.sink.fits_canvas())
            && initial.settings.target != isocast_protocol::virtual_camera::Target::Source
        {
            // Already the right size, or fitted by the native sink.
            let ready = (frame, pts, covered);
            send(platform, status, output, ready, &mut latencies, fps)?;
            continue;
        }
        draw(platform, status, output, Some(frame), pts, covered)?;
    }
}

fn due(tick: u64, fps: u32, live_fps: u32) -> bool {
    let cadence = cadence(fps, live_fps);
    (tick % u64::from(fps)) as u32 * cadence % fps < cadence
}

fn cadence(fps: u32, live_fps: u32) -> u32 {
    if live_fps == 0 { 2.min(fps) } else { live_fps }
}

/// Count only scheduled sends in [start, end). Whole seconds have exactly
/// `cadence` sends, so a long system sleep never requires walking the backlog.
fn overdue(start: u64, end: u64, fps: u32, live_fps: u32) -> u64 {
    let ticks = end.saturating_sub(start);
    let second = u64::from(fps);
    ticks / second * u64::from(cadence(fps, live_fps))
        + (start..start + ticks % second)
            .filter(|&n| due(n, fps, live_fps))
            .count() as u64
}

fn repeat<P: Platform>(status: &Mutex<VirtualCameraStatus>, output: &mut Output<P>) -> Result<()> {
    output.clear_if_stale();
    if output.hiding() || !can_repeat(&output.cover, output.last_sent) {
        return Ok(());
    }
    let generation = match output.last_sent {
        Some((_, Some(generation))) => generation,
        Some((_, None)) => output.cover.times(),
        None => return Ok(()),
    };
    let Some(write) = output.cover_output.begin(generation) else {
        output.clear_if_stale();
        return Ok(());
    };
    if !can_repeat(&output.cover, output.last_sent) {
        clear_stale_last(
            &output.cover,
            output.last_sent,
            &mut output.sink_has_last,
            output.sink.as_mut(),
        );
        return Ok(());
    }
    let sent = output.sink.repeat_last()?;
    clear_stale_last(
        &output.cover,
        output.last_sent,
        &mut output.sink_has_last,
        output.sink.as_mut(),
    );
    drop(write);
    let mut status = status.lock();
    if sent {
        status.frames_sent += 1;
        status.frames_repeated += 1;
    } else if status.frames_sent != 0 {
        status.frames_dropped += 1;
    }
    Ok(())
}

fn draw<P: Platform>(
    platform: &P,
    status: &Arc<Mutex<VirtualCameraStatus>>,
    output: &mut Output<P>,
    frame: Option<P::Frame>,
    pts: Time,
    covered: Option<u64>,
) -> Result<()> {
    let size = output.size;
    let draw = match &mut output.draw {
        Some(draw) => draw,
        slot @ None => slot.insert(Draw::new(platform, size)?),
    };
    let frame = match frame {
        Some(frame) => {
            let Some(kept) = P::retain_frame(&frame, crate::FrameUse::Auxiliary) else {
                status.lock().frames_dropped += 1;
                return Ok(());
            };
            Some(kept)
        }
        None => None,
    };
    if !draw.in_flight.available()? {
        status.lock().frames_dropped += 1;
        return Ok(());
    }
    let Some(buffer) = draw.pool.take()? else {
        status.lock().frames_dropped += 1;
        return Ok(());
    };
    let picture = frame
        .as_ref()
        .map(|frame| draw.importer.import(frame))
        .transpose()?;
    let target = draw.importer.target(&buffer)?;
    let layer = picture.as_ref().map(|picture| {
        let mut layer = Layer::full(picture, size.0, size.1);
        layer.fit = isocast_protocol::Fit::Contain;
        layer.background = Some([0.0, 0.0, 0.0, 1.0]);
        layer
    });
    let mut encoder = draw.gpu.device.create_command_encoder(&Default::default());
    draw.renderer.encode(
        &draw.gpu,
        &mut encoder,
        &target,
        layer.as_slice(),
        size,
        wgpu::Color::BLACK,
    );
    let done = draw.in_flight.submit(&draw.gpu, encoder.finish());
    let completed = output.completed.clone();
    let status = status.clone();
    PendingFrame::new(buffer, done.clone()).then(move |buffer, _| {
        let _held = (frame, picture);
        if completed
            .try_send(Ready::Camera(buffer, pts, covered))
            .is_err()
        {
            status.lock().frames_dropped += 1;
        }
    });
    Ok(())
}

fn receive<P: Platform>(
    platform: &P,
    status: &Arc<Mutex<VirtualCameraStatus>>,
    output: &mut Output<P>,
    ready: Ready<P::Frame>,
    latencies: &mut Vec<f64>,
    fps: u32,
) -> Result<()> {
    output.clear_if_stale();
    // A draw queued before the pause must not trigger a new draw or readback.
    if P::CAMERA_IS_MONITOR && crate::governor::monitor_fps(fps) == 0 && !output.hiding() {
        return Ok(());
    }
    match ready {
        Ready::Scene(frame, pts) => draw(platform, status, output, Some(frame), pts, None),
        Ready::Camera(frame, pts, covered) => {
            let ready = (frame, pts, covered);
            send(platform, status, output, ready, latencies, fps)
        }
    }
}

fn current_cover(cover: &Cover, generation: u64) -> bool {
    cover.is_on() && cover.times() == generation
}

fn can_send(cover: &Cover, pts: Time, covered: Option<u64>) -> bool {
    match covered {
        Some(generation) => current_cover(cover, generation),
        None => !cover.covers(pts),
    }
}

fn can_repeat(cover: &Cover, last_sent: Option<(Time, Option<u64>)>) -> bool {
    match last_sent {
        Some((pts, None)) => !cover.covers(pts),
        Some((_, Some(generation))) => generation == cover.times(),
        None => false,
    }
}

fn send<P: Platform>(
    platform: &P,
    status: &Mutex<VirtualCameraStatus>,
    output: &mut Output<P>,
    (buffer, pts, covered): (P::Frame, Time, Option<u64>),
    latencies: &mut Vec<f64>,
    fps: u32,
) -> Result<()> {
    // Includes a GPU completion that missed both edges of the cover.
    output.clear_if_stale();
    let generation = covered.unwrap_or_else(|| output.cover.times());
    let Some(write) = output.cover_output.begin(generation) else {
        output.clear_if_stale();
        status.lock().frames_dropped += 1;
        return Ok(());
    };
    if !can_send(&output.cover, pts, covered) {
        clear_stale_last(
            &output.cover,
            output.last_sent,
            &mut output.sink_has_last,
            output.sink.as_mut(),
        );
        status.lock().frames_dropped += 1;
        return Ok(());
    }
    let sent = output.sink.send_with_cover(&buffer, pts, generation)?;
    if sent {
        output.last_sent = Some((pts, covered));
        output.sink_has_last = true;
        clear_stale_last(
            &output.cover,
            output.last_sent,
            &mut output.sink_has_last,
            output.sink.as_mut(),
        );
    }
    drop(write);
    let percentiles = if sent {
        if let Some(times) = covered {
            output.camera.shown.fetch_max(times, Ordering::SeqCst);
        }
        latencies.push(platform.now().saturating_since(pts).as_secs_f64() * 1e6);
        if latencies.len() >= 600 || latencies.len().is_multiple_of(fps as usize) {
            let mut sorted = latencies.clone();
            sorted.sort_by(f64::total_cmp);
            let p50 = sorted[sorted.len() / 2];
            let p99 = sorted[(sorted.len() * 99 / 100).min(sorted.len() - 1)];
            if latencies.len() >= 600 {
                latencies.clear();
            }
            Some((p50, p99))
        } else {
            None
        }
    } else {
        None
    };
    let mut status = status.lock();
    if sent {
        status.frames_sent += 1;
        if let Some((p50, p99)) = percentiles {
            status.enqueue_latency_us.p50 = p50;
            status.enqueue_latency_us.p99 = p99;
        }
    } else {
        status.frames_dropped += 1;
    }
    Ok(())
}

#[cfg(test)]
mod cadence_tests {
    use super::{due, overdue};

    #[test]
    fn a_source_camera_waiting_for_cover_cannot_take_live_program_after_off() {
        use super::*;
        use crate::source::{FrameSlot, Timeline};

        let cover = Arc::new(Cover::default());
        let slot = FrameSlot::program(Arc::new(Timeline::default()), &cover);
        let start = Time::from_nanos(10);
        cover.on(start, true);
        let generation = cover.times();
        let covered_from = AtomicI64::new(start.as_nanos());
        slot.push_program("card", start, generation);
        let pick = |from| {
            let (frame, time) = slot.wait_from(from, Duration::ZERO)?;
            Input::covered(&cover, generation, &covered_from, frame, time)
        };
        assert!(matches!(pick(start), Some(Input::Covered("card", _, _))));

        // A's worker has read the lower bound; main switches back to B
        // before wait_from returns. Off does not bump the generation.
        let from = Time::from_nanos(covered_from.load(Ordering::SeqCst));
        let live = Time::from_nanos(20);
        cover.off(live);
        covered_from.store(i64::MAX, Ordering::SeqCst);
        slot.push_program("private B", live, generation);
        assert_eq!(
            slot.wait_from(from, Duration::ZERO),
            Some(("private B", live))
        );
        assert!(pick(from).is_none(), "sent B to A's recipients");

        cover.on(Time::from_nanos(30), true);
        covered_from.store(30, Ordering::SeqCst);
        slot.push_program("new card", Time::from_nanos(30), cover.times());
        assert!(pick(from).is_none(), "tagged a later cut as the old one");
    }

    #[test]
    fn camera_cover_completions_must_still_belong_to_this_cut() {
        use super::*;
        let gate = Cover::default();
        let pts = Time::from_nanos(10);
        gate.on(pts, true);
        let old = Some(gate.times());
        assert!(can_send(&gate, pts, old));
        gate.off(Time::from_nanos(20));
        assert!(!can_send(&gate, pts, old));
        assert!(can_send(&gate, Time::from_nanos(21), None));
        gate.on(Time::from_nanos(30), true);
        assert!(!can_send(&gate, pts, old));
        assert!(can_send(&gate, Time::from_nanos(30), Some(gate.times())));
    }

    #[test]
    fn repeat_blocks_stale_frame_after_quick_cover_toggle_and_running_resets_shown() {
        use super::*;
        let gate = Cover::default();
        assert!(!can_repeat(&gate, None));
        let before = Some((Time::from_nanos(25), None));
        assert!(can_repeat(&gate, before));
        gate.on(Time::from_nanos(30), true);
        let first = gate.times();
        assert!(!can_repeat(&gate, before));
        gate.off(Time::from_nanos(31));
        assert!(!can_repeat(&gate, before));
        let card = Some((Time::from_nanos(30), Some(first)));
        assert!(can_repeat(&gate, card));
        assert!(can_repeat(&gate, Some((Time::from_nanos(31), None))));
        gate.on(Time::from_nanos(40), true);
        assert!(!can_repeat(&gate, card));

        let camera = Arc::new(CameraCover::default());
        camera.shown.store(5, Ordering::SeqCst);
        let running = Running::new(camera.clone());
        assert_eq!(camera.shown.load(Ordering::SeqCst), 0);
        assert!(camera.running.load(Ordering::SeqCst));
        drop(running);
        assert!(!camera.running.load(Ordering::SeqCst));
    }

    #[test]
    fn clear_stale_last_clears_once_per_cover_invalidation() {
        use super::*;
        struct SpySink(usize);
        impl CameraSink<()> for SpySink {
            fn send(&mut self, _: &(), _: Time) -> Result<bool> {
                Ok(true)
            }
            fn clear_last(&mut self) {
                self.0 += 1;
            }
        }
        let gate = Cover::default();
        let mut sink = SpySink(0);
        let mut has_last = true;
        let live = Some((Time::from_nanos(25), None));
        clear_stale_last(&gate, live, &mut has_last, &mut sink);
        assert_eq!((sink.0, has_last), (0, true));
        gate.on(Time::from_nanos(30), false);
        clear_stale_last(&gate, live, &mut has_last, &mut sink);
        clear_stale_last(&gate, live, &mut has_last, &mut sink);
        assert_eq!((sink.0, has_last), (1, false));
        let gen1 = gate.times();
        has_last = true;
        let card1 = Some((Time::from_nanos(30), Some(gen1)));
        gate.off(Time::from_nanos(31));
        clear_stale_last(&gate, card1, &mut has_last, &mut sink);
        assert_eq!((sink.0, has_last), (1, true));
        gate.on(Time::from_nanos(40), true);
        clear_stale_last(&gate, card1, &mut has_last, &mut sink);
        assert_eq!((sink.0, has_last), (2, false));
    }
    #[test]
    fn overdue_counts_only_sends_due_before_the_wake_tick() {
        for (rate, missed) in [(30, 30), (15, 15), (5, 5), (0, 2)] {
            assert_eq!(overdue(1, 31, 30, rate), missed);
        }
        // A partial second off-grid, across a second boundary and at a
        // non-divisor rate; the wake tick itself hasn't been missed.
        for rate in [0, 5, 15, 24] {
            for start in 0..24 {
                for end in start..=start + 50 {
                    assert_eq!(
                        overdue(start, end, 24, rate),
                        (start..end).filter(|&n| due(n, 24, rate)).count() as u64
                    );
                }
            }
        }
    }

    #[test]
    fn reduced_and_held_camera_stay_on_the_canvas_grid_and_recover_without_backlog() {
        for fps in [1, 24, 25, 30, 60, 120] {
            for (sec, cap) in [fps, fps.min(15), fps.min(5), 0, fps]
                .into_iter()
                .enumerate()
            {
                let start = sec as u64 * u64::from(fps);
                let n = (start..start + u64::from(fps))
                    .filter(|tick| due(*tick, fps, cap))
                    .count();
                assert_eq!(n as u32, if cap == 0 { fps.min(2) } else { cap });
            }
        }
    }
}
