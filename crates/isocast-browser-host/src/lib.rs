//! isocastd's side of a browser source, on every OS: start an
//! `isocast-browser` helper process for the page, read its pictures and
//! sound (crates/isocast-browser-protocol), and keep it running. The page's
//! browser engine never runs inside isocastd: a helper that can't start
//! fails only its source, with the helper's own advice; a crash, a hang or
//! a page that grows past the memory cap restarts the helper with backoff
//! while the engine and its other sources keep running.
//!
//! The platform ([`HelperOs`]) supplies the helper's command, confines the
//! started process and everything it starts (so they all end with the
//! source or with isocastd, and their memory is counted together), and the
//! host clock. Windows uses this (a kill-on-close job); Linux still has its
//! own copy (crates/isocast-platform-linux/src/browser.rs) until it moves
//! here.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use isocast_browser_protocol as protocol;
use isocast_engine::{
    AudioSink, BrowserAudioStamper, BrowserAudioTiming, BrowserControl, BrowserPage, CaptureFormat,
    FramePool, OwnPage, PageLocation, SAMPLE_RATE, Time, VideoSink,
};

/// How often startup waits check whether the source was stopped.
const POLL: Duration = Duration::from_millis(100);
/// How long to let a helper exit on its own after `FAIL` or EOF before killing it.
const FAIL_EXIT_GRACE: Duration = Duration::from_millis(500);
/// How often the watchdog checks the helper tree's memory.
const MEMORY_CHECK: Duration = Duration::from_secs(2);

/// What the platform does for the host.
pub trait HelperOs: Send + Sync + 'static {
    /// The helper's command: its program and any arguments before the
    /// page's, with the OS's process options (no console window, death with
    /// isocastd). The host sets stdin, stdout and stderr.
    fn command(&self) -> Command;
    /// Confine a just-started helper and everything it will start. On an
    /// error the host kills the child and the source fails.
    fn adopt(&self, child: &Child) -> Result<Box<dyn Confinement>>;
    /// The host clock that pictures and sound are stamped on.
    fn now(&self) -> Time;
    /// Unix wall-clock microseconds corresponding to [`Self::now`], for
    /// anchoring `Date.now()` page audio timestamps.
    fn wall_micros(&self) -> Option<u64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_micros()).ok())
    }
    /// Advice from a helper that ended before loading the page: its exit
    /// code, its `FAIL` reason if it sent one, and the end of its stderr.
    fn explain_start_failure(
        &self,
        status: Option<i32>,
        reason: Option<&str>,
        stderr: &str,
    ) -> String;
}

/// A started helper's process tree.
pub trait Confinement: Send + Sync {
    /// End the helper and every process it started.
    fn kill(&self);
    /// The resident memory of the helper and its processes, in MiB.
    fn memory_mb(&self) -> u64;
}

/// Limits and delays (shorter ones in tests).
#[derive(Clone, Debug)]
pub struct Timing {
    /// How long a new helper may take to say it is loading the page.
    pub start: Duration,
    /// No picture or beat for this long from a loaded page: the helper hung.
    pub hang: Duration,
    /// Restart delays after a failure, the last repeated.
    pub backoff: Vec<Duration>,
    /// A helper that ran this long before failing starts the backoff afresh.
    pub stable: Duration,
    /// The helper and its processes together; more, and it's restarted.
    pub memory_cap_mb: u64,
    /// Frame pools that fail in a row (a GPU upload that broke) before the
    /// source stops: a new pool can't fix a lost device.
    pub pool_failures: usize,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(30),
            hang: Duration::from_secs(10),
            backoff: [1, 2, 4, 8, 30].map(Duration::from_secs).to_vec(),
            stable: Duration::from_secs(60),
            memory_cap_mb: std::env::var("ISOCAST_BROWSER_MEMORY_MB")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&v| v >= 128)
                .unwrap_or(1536),
            pool_failures: 3,
        }
    }
}

/// Linear resampling of interleaved stereo to [`SAMPLE_RATE`].
#[derive(Default)]
struct Resampler {
    position: f64,
    last: [f32; 2],
}

impl Resampler {
    fn run(&mut self, rate: u32, samples: Vec<f32>) -> Vec<f32> {
        if rate == SAMPLE_RATE || rate == 0 || samples.len() < 2 {
            return samples;
        }
        let input: Vec<[f32; 2]> = samples.as_chunks::<2>().0.to_vec();
        let step = f64::from(rate) / f64::from(SAMPLE_RATE);
        let last = self.last;
        let frame = |i: isize| if i < 0 { last } else { input[i as usize] };
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize * 2 + 2);
        while self.position < (input.len() - 1) as f64 {
            let i = self.position.floor();
            let t = (self.position - i) as f32;
            let (a, b) = (frame(i as isize), frame(i as isize + 1));
            out.extend([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            self.position += step;
        }
        self.position -= input.len() as f64;
        self.last = input[input.len() - 1];
        out
    }
}

/// One page's settings, owned.
#[derive(Clone)]
struct Spec {
    /// Size, rate and audio: nothing private.
    args: Vec<String>,
    /// The page and its CSS, the first line on the helper's stdin: a URL
    /// can carry a token, and other processes can read a command line.
    page: String,
    width: u32,
    height: u32,
    /// What hears one of Isocast's own pages.
    own: Option<OwnPage>,
}

impl Spec {
    fn new(page: &BrowserPage<'_>, audio: bool) -> Self {
        let location = match page.location {
            PageLocation::Url(url) => protocol::Location::Url(url.into()),
            #[cfg(unix)]
            PageLocation::File(path) => protocol::Location::File(
                std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec(),
            ),
            #[cfg(not(unix))]
            PageLocation::File(path) => {
                protocol::Location::File(path.to_string_lossy().into_owned().into_bytes())
            }
        };
        let mut args: Vec<String> = vec![
            "--width".into(),
            page.width.to_string(),
            "--height".into(),
            page.height.to_string(),
            "--fps".into(),
            page.fps.to_string(),
        ];
        if audio {
            args.push("--audio".into());
        }
        if page.own.is_some() {
            args.push("--own".into());
        }
        Self {
            args,
            page: protocol::page_line(&location, page.css),
            width: page.width,
            height: page.height,
            own: page.own.clone(),
        }
    }
}

/// A started helper, confined.
struct Process {
    child: Child,
    tree: Box<dyn Confinement>,
    started: Instant,
    stderr: Arc<Mutex<String>>,
}

impl Process {
    fn spawn(os: &dyn HelperOs, spec: &Spec) -> Result<(Self, ChildStdin, ChildStdout)> {
        let mut command = os.command();
        let program = command.get_program().to_string_lossy().into_owned();
        let mut child = command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {program}"))?;
        let tree = match os.adopt(&child) {
            Ok(tree) => tree,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };
        // Guard the child right away so any error below stops and reaps it.
        let mut process = Self {
            child,
            tree,
            started: Instant::now(),
            stderr: Arc::new(Mutex::new(String::new())),
        };
        // Drain stderr before writing the page line (done under `wait_ready`'s
        // timeout) so neither pipe can deadlock startup.
        if let Some(err) = process.child.stderr.take() {
            let keep = process.stderr.clone();
            std::thread::Builder::new()
                .name("browser-helper-log".into())
                .spawn(move || {
                    for line in BufReader::new(err).lines().map_while(Result::ok) {
                        if line.starts_with("warning: ") {
                            isocast_diagnostics::diagnostic!("warn"; "isocast-browser: {line}");
                        } else {
                            isocast_diagnostics::diagnostic!("info"; "isocast-browser: {line}");
                        }
                        let mut kept = keep.lock().unwrap_or_else(|e| e.into_inner());
                        if kept.len() < 8192 {
                            kept.push_str(&line);
                            kept.push('\n');
                        }
                    }
                })
                .context("starting the browser helper log thread")?;
        }
        let stdin = process.child.stdin.take().context("helper stdin")?;
        let stdout = process.child.stdout.take().context("helper stdout")?;
        Ok((process, stdin, stdout))
    }

    fn stop(&mut self) {
        self.tree.kill();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the reader thread shares with the control and watchdog.
struct Shared {
    os: Arc<dyn HelperOs>,
    stdin: Mutex<Option<ChildStdin>>,
    loaded: AtomicBool,
    stop: AtomicBool,
    /// Host-clock nanos of the last picture or beat (or of the helper's
    /// start, or of the page being loaded again).
    last_frame: AtomicU64,
    restarts: AtomicU64,
    /// Generation counter + condvar waking the watchdog and backoff waits.
    /// Leaf lock: never acquire `stdin` while holding `wake_lock`.
    wake_lock: Mutex<u64>,
    wake: Condvar,
}

impl Shared {
    fn now_nanos(&self) -> u64 {
        self.os.now().as_nanos().max(0) as u64
    }

    fn alive(&self) {
        self.last_frame.store(self.now_nanos(), Ordering::SeqCst);
    }

    fn notify(&self) {
        let mut seq = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake.notify_all();
    }

    fn wake_seq(&self) -> u64 {
        *self.wake_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_for_wake(&self, seen: u64, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        let seq = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        if *seq != seen {
            return;
        }
        let _ = self
            .wake
            .wait_timeout(seq, timeout)
            .unwrap_or_else(|e| e.into_inner());
    }

    fn write_command(stdin: &mut Option<ChildStdin>, line: &str) {
        if let Some(pipe) = stdin.as_mut()
            && writeln!(pipe, "{line}").and_then(|_| pipe.flush()).is_err()
        {
            *stdin = None;
        }
    }

    fn command(&self, line: &str) {
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        Self::write_command(&mut stdin, line);
    }

    fn set_loaded(&self, loaded: bool) {
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        // Back on air: the hang clock starts now, before `loaded` turns the
        // check on, so time off air (no pictures, by design) never counts.
        if loaded {
            self.alive();
        }
        self.loaded.store(loaded, Ordering::SeqCst);
        if loaded {
            self.notify();
        }
        Self::write_command(&mut stdin, if loaded { "load" } else { "unload" });
    }

    /// Install a newly started helper's stdin and send `unload` if off air,
    /// serialized with `set_loaded`. Returns false if already stopped.
    fn install_stdin(&self, pipe: ChildStdin) -> bool {
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped() {
            return false;
        }
        *stdin = Some(pipe);
        if !self.loaded.load(Ordering::SeqCst) {
            Self::write_command(&mut stdin, "unload");
        }
        true
    }

    fn try_close_stdin(&self) {
        match self.stdin.try_lock() {
            Ok(mut stdin) => *stdin = None,
            Err(TryLockError::Poisoned(err)) => *err.into_inner() = None,
            Err(TryLockError::WouldBlock) => {}
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Sleep `delay`, or less if the source is stopped meanwhile. False if
    /// it was.
    fn wait(&self, delay: Duration) -> bool {
        let until = Instant::now() + delay;
        let mut seq = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stopped() {
                return false;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            seq = self
                .wake
                .wait_timeout(seq, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct Control(Arc<Shared>);

impl BrowserControl for Control {
    fn refresh(&self) {
        // The hang clock starts again: the page is loading anew.
        self.0.alive();
        self.0.command("reload");
    }

    fn set_loaded(&self, loaded: bool) {
        self.0.set_loaded(loaded);
    }
}

/// A running browser source; dropping it stops the helper.
pub struct BrowserCapture {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl BrowserCapture {
    /// How many times the helper has been restarted.
    pub fn restarts(&self) -> u64 {
        self.shared.restarts.load(Ordering::SeqCst)
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.notify();
        // Closing stdin ends the helper; don't block if a command is stuck on
        // a full pipe, because the woken watchdog kills the helper.
        self.shared.try_close_stdin();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Start rendering `page` in a helper from `os`, delivering pictures drawn
/// into pools from `make_pool` (a new one replaces a pool that failed).
/// Fails, with the helper's advice, if it can't load the page at all.
pub fn start<P, F>(
    os: Arc<dyn HelperOs>,
    timing: Timing,
    page: &BrowserPage<'_>,
    mut make_pool: F,
    sink: VideoSink<P::Frame>,
    audio: Option<AudioSink>,
) -> Result<(BrowserCapture, CaptureFormat, Arc<dyn BrowserControl>)>
where
    P: FramePool + 'static,
    P::Frame: Send + 'static,
    F: FnMut() -> Result<P> + Send + 'static,
{
    let spec = Spec::new(page, audio.is_some());
    let pool = make_pool()?;
    let shared = Arc::new(Shared {
        last_frame: AtomicU64::new(os.now().as_nanos().max(0) as u64),
        os,
        stdin: Mutex::new(None),
        loaded: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        restarts: AtomicU64::new(0),
        wake_lock: Mutex::new(0),
        wake: Condvar::new(),
    });
    // The first start is checked here, so a broken install is an error the
    // caller sees, not a blank source. The source's own thread starts every
    // helper (the engine opens sources on short-lived threads).
    let (ready, started) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let start_timeout = timing.start;
    let thread = std::thread::Builder::new()
        .name("browser-source".into())
        .spawn({
            let shared = shared.clone();
            move || {
                let (process, reader) = match start_helper(&shared, &spec, &timing) {
                    Ok(started) => started,
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() || shared.stopped() {
                    return;
                }
                let source = Source {
                    shared,
                    spec,
                    timing,
                    sink,
                    audio,
                };
                source.run(process, reader, pool, make_pool)
            }
        })
        .context("starting the browser source thread")?;
    match started.recv_timeout(start_timeout + Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = thread.join();
            return Err(err);
        }
        Err(_) => {
            // wait_ready kills a helper that doesn't start in time; this
            // only covers the spawn itself hanging.
            shared.stop.store(true, Ordering::SeqCst);
            shared.notify();
            bail!(
                "browser source helper didn't start the page within {} s",
                start_timeout.as_secs()
            );
        }
    }
    Ok((
        BrowserCapture {
            shared: shared.clone(),
            thread: Some(thread),
        },
        CaptureFormat {
            width: page.width,
            height: page.height,
            fps: page.fps,
        },
        Arc::new(Control(shared)),
    ))
}

type Reader = BufReader<ChildStdout>;

/// Start a helper and wait for its `REDY`; its stdin goes to `shared`.
fn start_helper(shared: &Shared, spec: &Spec, timing: &Timing) -> Result<(Process, Reader)> {
    if shared.stopped() {
        bail!("browser source stopped");
    }
    let (mut process, mut stdin, stdout) = Process::spawn(&*shared.os, spec)?;
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    wait_ready(
        shared,
        &mut process,
        &mut stdin,
        &spec.page,
        &mut reader,
        timing.start,
    )?;
    if !shared.install_stdin(stdin) {
        bail!("browser source stopped");
    }
    Ok((process, reader))
}

/// Write the page line and wait for the helper's `REDY` (or its failure),
/// giving up early if the source is stopped.
fn wait_ready(
    shared: &Shared,
    process: &mut Process,
    stdin: &mut ChildStdin,
    page: &str,
    reader: &mut Reader,
    timeout: Duration,
) -> Result<()> {
    let (send, receive) = std::sync::mpsc::channel();
    let (wrote_tx, wrote_rx) = std::sync::mpsc::channel();
    // Write the page line and read the first record on scoped threads so a
    // helper that stalls before reading stdin (e.g. large hex-encoded CSS)
    // still times out and is stopped before the scope joins.
    let (outcome, exit_status) = std::thread::scope(|scope| {
        let writing = scope.spawn(move || {
            let _ = stdin.write_all(page.as_bytes()).and_then(|_| stdin.flush());
            let _ = wrote_tx.send(());
        });
        let reading = scope.spawn(move || {
            let result = (|| -> Result<Result<(), String>> {
                match protocol::read_header(reader)? {
                    Some(protocol::Header::Ready) => Ok(Ok(())),
                    Some(protocol::Header::Fail { len }) => {
                        let mut reason = vec![0; len];
                        reader.read_exact(&mut reason)?;
                        Ok(Err(String::from_utf8_lossy(&reason).into_owned()))
                    }
                    Some(other) => bail!("browser helper started with {other:?}"),
                    None => Ok(Err(String::new())),
                }
            })();
            let _ = send.send(result);
        });
        let deadline = Instant::now() + timeout;
        let mut result = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if shared.stopped() || left.is_zero() {
                break None;
            }
            match receive.recv_timeout(POLL.min(left)) {
                Ok(result) => break Some(result),
                Err(RecvTimeoutError::Disconnected) => {
                    break Some(Err(anyhow!(
                        "reading the browser helper's startup record ended unexpectedly"
                    )));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        let mut exit_status = None;
        if matches!(result, Some(Ok(Ok(())))) {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if shared.stopped() || left.is_zero() {
                    process.stop();
                    result = None;
                    break;
                }
                match wrote_rx.recv_timeout(POLL.min(left)) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        } else if matches!(result, Some(Ok(Err(_)))) {
            // Give the helper a moment to exit with its own code, then stop
            // it inside the scope so a blocked writer cannot hang the join.
            let grace = Instant::now() + FAIL_EXIT_GRACE;
            while !shared.stopped() && Instant::now() < grace {
                if let Ok(Some(status)) = process.child.try_wait() {
                    exit_status = Some(status);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if exit_status.is_none() {
                exit_status = process.child.try_wait().ok().flatten();
            }
            process.stop();
        } else {
            // A bad record, hung start or stopped source: killing it ends
            // both the read and the page write.
            process.stop();
        }
        let _ = reading.join();
        let _ = writing.join();
        (result, exit_status)
    });
    match outcome {
        Some(Ok(Ok(()))) => Ok(()),
        Some(Ok(Err(reason))) => {
            let status = exit_status.and_then(|s| s.code());
            if !shared.stopped() {
                std::thread::sleep(Duration::from_millis(50)); // let stderr arrive
            }
            let stderr = process
                .stderr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let reason = (!reason.is_empty()).then_some(reason.as_str());
            Err(anyhow!(
                shared.os.explain_start_failure(status, reason, &stderr)
            ))
        }
        Some(Err(err)) => Err(err),
        None if shared.stopped() => Err(anyhow!("browser source stopped")),
        None => Err(anyhow!(
            "browser source helper didn't start the page within {} s",
            timeout.as_secs()
        )),
    }
}

/// Why reading a helper ended.
enum Ended {
    /// The helper closed its output or sent something wrong.
    Helper(anyhow::Error),
    /// The frame pool failed (a GPU upload): the helper is fine, the pool
    /// isn't.
    Pool(anyhow::Error),
}

struct Source<P: FramePool> {
    shared: Arc<Shared>,
    spec: Spec,
    timing: Timing,
    sink: VideoSink<P::Frame>,
    audio: Option<AudioSink>,
}

impl<P: FramePool> Source<P> {
    /// Read pictures and sound until stopped, restarting the helper after a
    /// crash, a hang or too much memory, and replacing a failed pool.
    fn run(
        &self,
        mut process: Process,
        reader: Reader,
        mut pool: P,
        mut make_pool: impl FnMut() -> Result<P>,
    ) {
        let shared = &*self.shared;
        let mut failures = 0usize;
        let mut pool_failures = 0usize;
        let mut pool_since = Instant::now();
        let mut reader = Some(reader);
        loop {
            let input = reader.take().expect("a started helper has a reader");
            shared.alive();
            let reading_ended = AtomicBool::new(false);
            let (why, pool_failed) = std::thread::scope(|scope| {
                struct EndGuard<'a> {
                    ended: &'a AtomicBool,
                    shared: &'a Shared,
                }
                impl Drop for EndGuard<'_> {
                    fn drop(&mut self) {
                        self.ended.store(true, Ordering::SeqCst);
                        self.shared.notify();
                    }
                }
                let reading = scope.spawn(|| {
                    let _guard = EndGuard {
                        ended: &reading_ended,
                        shared,
                    };
                    self.read(input, &mut pool)
                });
                // The watchdog: stop, hang, memory.
                let mut checked = Instant::now();
                let why = loop {
                    let seen = shared.wake_seq();
                    if reading_ended.load(Ordering::SeqCst) {
                        break None;
                    }
                    if shared.stopped() {
                        break Some("stopped".to_string());
                    }
                    let mut wait = MEMORY_CHECK;
                    // Read `loaded` before `last_frame` (the reverse of
                    // `set_loaded`) so returning on air after a long unload
                    // never pairs `loaded = true` with a stale timestamp.
                    if shared.loaded.load(Ordering::SeqCst) {
                        let now = shared.now_nanos();
                        let last = shared.last_frame.load(Ordering::SeqCst);
                        let idle = Duration::from_nanos(now.saturating_sub(last));
                        if idle > self.timing.hang {
                            if shared.loaded.load(Ordering::SeqCst) {
                                break Some(format!(
                                    "no picture for {} s (the page or its browser hung)",
                                    idle.as_secs()
                                ));
                            }
                        } else {
                            let left = self
                                .timing
                                .hang
                                .saturating_sub(idle)
                                .saturating_add(Duration::from_millis(1));
                            wait = wait.min(left);
                        }
                    }
                    let since_mem = checked.elapsed();
                    if since_mem >= MEMORY_CHECK {
                        checked = Instant::now();
                        let used = process.tree.memory_mb();
                        if used > self.timing.memory_cap_mb {
                            break Some(format!(
                                "it used {used} MB, over the {} MB cap",
                                self.timing.memory_cap_mb
                            ));
                        }
                    } else {
                        wait = wait.min(MEMORY_CHECK - since_mem);
                    }
                    shared.wait_for_wake(seen, wait);
                };
                // Close stdin (without blocking on a full pipe), then end the
                // helper to unblock both the reader and any stuck writer.
                shared.try_close_stdin();
                let status = process.child.try_wait().ok().flatten();
                process.stop();
                *shared.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let read_result = reading.join();
                let status = status
                    .or_else(|| process.child.try_wait().ok().flatten())
                    .map_or("killed".into(), |s| s.to_string());
                match (why, read_result) {
                    (Some(why), _) => (why, None),
                    (None, Ok(Ok(()))) => {
                        (format!("the helper closed its output ({status})"), None)
                    }
                    (None, Ok(Err(Ended::Helper(err)))) => (format!("{err:#} ({status})"), None),
                    (None, Ok(Err(Ended::Pool(err)))) => {
                        (format!("its frames couldn't be stored: {err:#}"), Some(err))
                    }
                    (None, Err(_)) => (format!("reading the helper panicked ({status})"), None),
                }
            });
            if shared.stopped() {
                return;
            }
            let need_pool = pool_failed.is_some();
            if let Some(err) = pool_failed {
                // A broken pool (a failed GPU upload) can't be used again:
                // a new one, a few times, then the source stops with why.
                if pool_since.elapsed() > self.timing.stable {
                    pool_failures = 0;
                }
                pool_failures += 1;
                pool_since = Instant::now();
                if pool_failures >= self.timing.pool_failures {
                    (self.sink.stopped)(format!(
                        "browser source stopped: its frames couldn't be stored {pool_failures} times in a row: {err:#}"
                    ));
                    return;
                }
            }
            if process.started.elapsed() > self.timing.stable {
                failures = 0;
            }
            let delay = self.timing.backoff[failures.min(self.timing.backoff.len() - 1)];
            failures += 1;
            shared.restarts.fetch_add(1, Ordering::SeqCst);
            isocast_diagnostics::diagnostic!("warn";
                "isocastd: browser source restarting its page in {} s: {why}", delay.as_secs()
            );
            if !shared.wait(delay) {
                return;
            }
            if need_pool {
                match make_pool() {
                    Ok(fresh) => pool = fresh,
                    Err(err) => {
                        (self.sink.stopped)(format!(
                            "browser source stopped: no new frame pool: {err:#}"
                        ));
                        return;
                    }
                }
            }
            match start_helper(shared, &self.spec, &self.timing) {
                Ok((started, input)) => {
                    process = started;
                    reader = Some(input);
                }
                Err(_) if shared.stopped() => return,
                Err(err) => {
                    // Not even starting (uninstalled meanwhile?): the source stops.
                    (self.sink.stopped)(format!("{err:#}"));
                    return;
                }
            }
        }
    }

    /// Pictures and sound until the helper's output ends or breaks.
    fn read(&self, mut reader: impl Read, pool: &mut P) -> Result<(), Ended> {
        let shared = &*self.shared;
        let spec = &self.spec;
        let helper = Ended::Helper;
        let mut discard = Vec::new();
        struct StamperGuard<'a> {
            sink: Option<&'a AudioSink>,
            stamper: BrowserAudioStamper,
            now: &'a dyn Fn() -> Time,
        }
        impl Drop for StamperGuard<'_> {
            fn drop(&mut self) {
                if let Some(sink) = self.sink
                    && let Some((until, gap)) = self.stamper.finish((self.now)())
                {
                    (sink.report_gap)(until, gap);
                }
            }
        }
        // A restarted helper cannot continue the previous one's sample clock.
        let now_fn = || shared.os.now();
        let mut audio_guard = StamperGuard {
            sink: self.audio.as_ref(),
            stamper: BrowserAudioStamper::default(),
            now: &now_fn,
        };
        let mut resampler = Resampler::default();
        let mut last_frame: Option<Time> = None;
        loop {
            let Some(header) = protocol::read_header(&mut reader).map_err(helper)? else {
                return Ok(());
            };
            match header {
                // A beat: the page is loading or still, without new pictures.
                protocol::Header::Ready => shared.alive(),
                header @ (protocol::Header::Frame { .. } | protocol::Header::TimedFrame { .. }) => {
                    let (width, height, age_us) = match header {
                        protocol::Header::Frame { width, height } => (width, height, 0),
                        protocol::Header::TimedFrame {
                            width,
                            height,
                            age_us,
                        } => (width, height, age_us),
                        _ => unreachable!(),
                    };
                    let arrived = shared.os.now();
                    if (width, height) != (spec.width, spec.height) {
                        return Err(helper(anyhow!(
                            "browser helper sent {width}x{height} pictures, not {}x{}",
                            spec.width,
                            spec.height
                        )));
                    }
                    let row = width as usize * 4;
                    let len = row * height as usize;
                    let mut failed = None;
                    let mut drew = false;
                    let frame = pool
                        .draw(&mut |pixels, stride| {
                            drew = true;
                            let result = if stride == row {
                                reader.read_exact(&mut pixels[..len])
                            } else {
                                (0..height as usize).try_for_each(|y| {
                                    reader.read_exact(&mut pixels[y * stride..y * stride + row])
                                })
                            };
                            if let Err(err) = result {
                                failed = Some(err);
                            }
                        })
                        .map_err(Ended::Pool)?;
                    if let Some(err) = failed {
                        return Err(helper(
                            anyhow::Error::from(err).context("reading a browser picture"),
                        ));
                    }
                    match frame {
                        Some(frame) => {
                            shared.alive();
                            // Video reference point: helper-measured capture age
                            // subtracted from header arrival on the host clock,
                            // clamped monotonic across variable readback times.
                            let raw =
                                arrived - Duration::from_micros(u64::from(age_us).min(500_000));
                            let captured = last_frame
                                .map_or(raw, |prev| raw.max(prev + Duration::from_nanos(1)));
                            last_frame = Some(captured);
                            (self.sink.frame)(frame, captured);
                        }
                        None => {
                            // Every pooled frame is still downstream: skip it.
                            if !drew {
                                discard.resize(len, 0);
                                reader
                                    .read_exact(&mut discard)
                                    .context("reading a browser picture")
                                    .map_err(helper)?;
                            }
                            shared.alive();
                        }
                    }
                }
                header @ (protocol::Header::Audio { .. } | protocol::Header::TimedAudio { .. }) => {
                    let (rate, timing, len) = match header {
                        protocol::Header::Audio { rate, len } => {
                            (rate, BrowserAudioTiming::Arrival, len)
                        }
                        protocol::Header::TimedAudio {
                            rate,
                            resumed: false,
                            end_us,
                            len,
                        } => (rate, BrowserAudioTiming::Continuous { end_us }, len),
                        protocol::Header::TimedAudio {
                            rate,
                            resumed: true,
                            end_us,
                            len,
                        } => (rate, BrowserAudioTiming::Resumed { end_us }, len),
                        _ => unreachable!(),
                    };
                    if len == 0 {
                        // Ordered before samples on every top-level document start.
                        if let Some(sink) = &self.audio
                            && let Some((until, gap)) = audio_guard.stamper.finish(shared.os.now())
                        {
                            (sink.report_gap)(until, gap);
                        }
                        audio_guard.stamper = BrowserAudioStamper::default();
                        resampler = Resampler::default();
                        continue;
                    }
                    let mut bytes = vec![0u8; len];
                    reader
                        .read_exact(&mut bytes)
                        .context("reading browser audio")
                        .map_err(helper)?;
                    let now = shared.os.now();
                    let wall_us = shared.os.wall_micros();
                    if let Some(sink) = &self.audio {
                        let samples: Vec<f32> = bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b))
                            .map(|s| if s.is_finite() { s } else { 0.0 })
                            .collect();
                        let samples = resampler.run(rate, samples);
                        let frames = samples.len() / 2;
                        if frames > 0
                            && let Some((at, gap)) = audio_guard
                                .stamper
                                .stamp_timed(frames, timing, wall_us, now)
                        {
                            if let Some(gap) = gap {
                                (sink.report_gap)(at, gap);
                            }
                            (sink.samples)(&samples, at);
                        }
                    }
                }
                protocol::Header::Page { len } => {
                    let mut text = vec![0; len];
                    reader
                        .read_exact(&mut text)
                        .context("reading the browser helper")
                        .map_err(helper)?;
                    if let Some(own) = &spec.own {
                        (own.0)(&String::from_utf8_lossy(&text));
                    }
                }
                protocol::Header::Fail { len } => {
                    let mut reason = vec![0; len];
                    reader
                        .read_exact(&mut reason)
                        .context("reading the browser helper")
                        .map_err(helper)?;
                    return Err(helper(anyhow!("{}", String::from_utf8_lossy(&reason))));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
