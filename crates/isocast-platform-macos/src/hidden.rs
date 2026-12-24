//! Leaving apps out of a display's picture (`hidden_apps`).
//!
//! A ScreenCaptureKit filter names running processes. Whatever windows,
//! menus and sheets they open later stay out too ("new or child windows from
//! these apps will be automatically removed as well", WWDC22 session 10155),
//! but nothing says so about a process that starts later: an app that opens
//! or relaunches would show until a new filter is in place. So every picture
//! passes a [`Gate`] first:
//!
//! - The gate looks at what runs *after* the picture arrived. A listed app
//!   can't be in a picture without running, so if one runs that the stream's
//!   filter doesn't name, the picture isn't delivered and nothing more from
//!   that stream is. The source keeps its last picture.
//! - A new stream then starts with a filter that names it. Every picture of
//!   that stream was drawn with that filter, so no timing has to be trusted
//!   about when an updated filter takes effect. The old stream is stopped
//!   once the new one's first picture went out.
//! - If the apps can't be listed or the stream doesn't start, the source
//!   keeps holding and tries again. Nothing falls back to the whole screen.
//! - An app that is hidden while it is on the screen is in the last picture.
//!   If no new one came in time, black takes that picture's place.
//!
//! What isn't an app's own window still shows: notification banners
//! (Notification Center's), its Dock tile, its name in the menu bar while it
//! is in front and, since macOS 26, its menu bar icon (Control Center's).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use isocast_protocol::api::{HOLDING_PICTURE, SHOWING_BLACK, STILL_HOLDING_PICTURE};
use isocast_protocol::{HiddenApp, app_names};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_graphics::{
    CGWindowListCreate, CGWindowListCreateDescriptionFromArray, CGWindowListOption,
    kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSBundle, NSString};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// How often to look for a listed app while no picture comes.
const WATCH: Duration = Duration::from_millis(100);
/// How soon to look again for an app that is still opening.
const OPENING_RETRY: Duration = Duration::from_millis(30);
/// How soon to try again after a failure.
const FAILED_RETRY: Duration = Duration::from_millis(250);
/// An app that has just started holds the picture even before it has a
/// window. After this long without one it runs in the background, and holds
/// the picture as soon as it owns a window.
const OPENING: Duration = Duration::from_secs(3);
/// A stream that sent no picture for this long is started again.
const FIRST_PICTURE: Duration = Duration::from_secs(3);
/// After this long the source says what keeps the app from being left out,
/// and black replaces a picture that shows it.
pub(crate) const LONG_HOLD: Duration = Duration::from_secs(2);
/// How soon to ask again what an app is whose bundle doesn't say.
const NAMELESS_RETRY: Duration = Duration::from_millis(250);

/// Maximum cached `bundle_path -> bundle_id` entries before clearing.
const MAX_BUNDLE_CACHE: usize = 2048;

/// One run of a program. The name is in it because a process can become
/// another program without a new id (`exec`). `ppid` is metadata from
/// `kinfo_proc` and is excluded from equality/hashing so reparenting to PID 1
/// keeps the same process entry and filter coverage.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Process {
    pub pid: i32,
    /// Parent process id (`kp_eproc.e_ppid`).
    pub ppid: i32,
    /// When it started, in microseconds since 1970.
    pub started: u64,
    pub name: [u8; 17],
}

impl PartialEq for Process {
    fn eq(&self, other: &Self) -> bool {
        (self.pid, self.started, self.name) == (other.pid, other.started, other.name)
    }
}

impl Eq for Process {}

impl Hash for Process {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.pid, self.started, self.name).hash(state);
    }
}

/// A bundle a program is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bundle {
    /// `None` where reading it would make macOS ask for permission.
    pub id: Option<String>,
    /// Its file's name, without `.app`.
    pub name: String,
    pub app: bool,
}

/// What a process is.
#[derive(Clone, Debug)]
pub(crate) struct Identity {
    /// The bundles it is in, the nearest first.
    pub bundles: Vec<Bundle>,
    /// The process macOS holds responsible for it: the app, for the services
    /// macOS runs for one (like Open and Save dialogs).
    pub responsible: i32,
    pub age: Duration,
    /// False while it may still turn out to be another app.
    pub settled: bool,
    /// True when `proc_pidpath` failed and `NSRunningApplication` did not
    /// identify the process yet; held if it owns an on-screen window.
    pub unknown_path: bool,
}

/// What the gate asks the Mac.
pub(crate) trait World: Send + Sync {
    /// Every process running now.
    fn processes(&self) -> Result<Vec<Process>>;
    fn identify(&self, process: &Process) -> Identity;
    /// The processes that own a window now, on screen or not (so ordered-out
    /// popups are still caught after a frame arrives).
    fn window_owners(&self) -> Result<HashSet<i32>>;
    /// The processes that own an on-screen window now, used only for PIDs
    /// past `OPENING` that own a window yet are absent from
    /// `SCShareableContent.applications()`.
    fn onscreen_window_owners(&self) -> Result<HashSet<i32>>;
    /// A clock that only goes forward.
    fn now(&self) -> Duration;
}

/// A process ScreenCaptureKit lists as an app, and its bundle id.
pub(crate) type App = (i32, String);

/// The capture of the display the gate decides about.
pub(crate) trait Screen {
    type Content;
    /// What can be captured, and its apps.
    fn content(&self) -> Result<(Self::Content, Vec<App>)>;
    /// Start stream `id` without the apps with these process ids. It offers
    /// its pictures to [`Gate::admit`].
    fn start(&self, id: u64, content: &Self::Content, hide: &[i32]) -> Result<()>;
    /// Stop every stream but these. Doesn't wait for them.
    fn keep(&self, streams: &[u64]);
}

/// Whether `id` is `app` or one of its own (`com.google.Chrome.app.…`).
fn belongs(app: &HiddenApp, id: &str) -> bool {
    id.get(..app.id.len()).is_some_and(|start| app.is(start))
        && matches!(id.as_bytes().get(app.id.len()), None | Some(b'.'))
}

impl Bundle {
    fn of(&self, app: &HiddenApp) -> bool {
        match &self.id {
            Some(id) => belongs(app, id),
            None => !app.name.is_empty() && self.name.eq_ignore_ascii_case(&app.name),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// The app itself: about to open a window.
    App,
    /// Something that runs for it. It matters once it owns a window.
    Helper,
}

/// What `identity` (or a ScreenCaptureKit-confirmed bundle id) is of the first
/// of `apps` it belongs to.
fn role(identity: &Identity, sck_id: Option<&str>, apps: &[HiddenApp]) -> Option<(Role, usize)> {
    let from_bundles = apps.iter().enumerate().find_map(|(at, app)| {
        let nearest = identity.bundles.first()?;
        let outer = identity.bundles[1..].iter().any(|b| b.of(app));
        let itself = nearest.app
            && nearest.of(app)
            && (!outer || nearest.id.as_deref().is_some_and(|id| app.is(id)));
        if itself {
            Some((Role::App, at))
        } else {
            (outer || nearest.of(app)).then_some((Role::Helper, at))
        }
    });
    if from_bundles.is_some() {
        return from_bundles;
    }
    let id = sck_id?;
    apps.iter()
        .position(|app| belongs(app, id))
        .map(|at| (Role::App, at))
}

struct List {
    revision: u64,
    apps: Vec<HiddenApp>,
}

struct Known {
    identity: Identity,
    /// Non-empty bundle id reported by `SCShareableContent`, kept separately
    /// from `identity.bundles` so re-identifying an unsettled process never
    /// wipes it or demotes `Role::App` to `Role::Helper`.
    sck_id: Option<String>,
    /// True once a process past `OPENING` owned a window in `OptionAll` while
    /// absent from `SCShareableContent.applications()`; restrict its window
    /// check to `OptionOnScreenOnly` so cached offscreen helper/XPC windows
    /// cannot freeze capture forever (cleared if SCK later lists the PID).
    sck_absent: bool,
    /// Until when (on the gate's clock) this process counts as still opening.
    opening_until: Duration,
    /// When it was last asked what it is.
    asked: Duration,
    /// Direct match from `identity.bundles` or `sck_id` (not via `responsible`).
    direct: Option<(Role, usize)>,
    /// Effective match, including `Role::Helper` inherited via `responsible`.
    role: Option<(Role, usize)>,
    look: u64,
}

impl Known {
    /// Whether this process is still unidentified and must fail closed:
    /// `Role::App` for a nameless `.app` (holds while opening or owning an
    /// on-screen window), `Role::Helper` for a helper inside a nameless `.app`
    /// or a process whose `proc_pidpath` failed (holds while owning an
    /// on-screen window).
    fn unidentified(&self) -> Option<Role> {
        if self.role.is_some() || self.sck_id.is_some() {
            return None;
        }
        if let Some(nearest) = self.identity.bundles.first() {
            if nearest.app && nearest.id.is_none() {
                return Some(Role::App);
            }
            if self.identity.bundles[1..]
                .iter()
                .any(|bundle| bundle.app && bundle.id.is_none())
            {
                return Some(Role::Helper);
            }
            return None;
        }
        self.identity.unknown_path.then_some(Role::Helper)
    }
}

/// Every process the gate has seen that still runs.
#[derive(Default)]
struct Seen {
    known: HashMap<Process, Known>,
    /// PID -> listed app index for processes with a direct match.
    direct_by_pid: HashMap<i32, usize>,
    list: u64,
    look: u64,
    looked: Duration,
}

impl Seen {
    /// Processes in `running` that must be identified outside the `seen` lock.
    /// On follow-up passes (`!already.is_empty()`), only checks for processes
    /// concurrently pruned while the lock was dropped.
    fn collect_to_identify(
        &mut self,
        running: &[Process],
        now: Duration,
        already: &HashMap<Process, Identity>,
    ) -> Vec<Process> {
        let retry_unsettled = already.is_empty();
        let mut asked_old = false;
        let mut out = Vec::new();
        for process in running {
            if already.contains_key(process) {
                continue;
            }
            let Some(known) = self.known.get_mut(process) else {
                out.push(*process);
                continue;
            };
            if retry_unsettled && !known.identity.settled {
                // One of the old ones at a time: asking takes a while.
                let old = now >= known.opening_until;
                let retry = if old { NAMELESS_RETRY } else { OPENING_RETRY };
                let waits = (old && asked_old) || now.saturating_sub(known.asked) < retry;
                if !waits {
                    asked_old |= old;
                    known.asked = now;
                    out.push(*process);
                }
            }
        }
        out
    }

    fn apply(
        &mut self,
        running: &[Process],
        now: Duration,
        mut identified: HashMap<Process, Identity>,
        list: &List,
    ) {
        let first_look = self.look == 0;
        let prev_looked = self.looked;
        let fresh = now >= prev_looked;
        if fresh {
            self.looked = now;
        }
        self.look += 1;
        let list_changed = self.list != list.revision;
        self.list = list.revision;
        let mut dirty = Vec::new();
        let mut direct_changed = false;

        for process in running {
            if let Some(identity) = identified.remove(process) {
                if let Some(known) = self.known.get_mut(process) {
                    known.look = self.look;
                    let changed = identity.bundles != known.identity.bundles
                        || identity.responsible != known.identity.responsible
                        || identity.unknown_path != known.identity.unknown_path;
                    known.identity = identity;
                    known.asked = now;
                    if changed {
                        dirty.push(*process);
                    }
                } else {
                    // On the first look, honour a process's real age so
                    // long-running background daemons don't look newly launched
                    // merely because the gate's clock started at zero.
                    let opening_until = if first_look {
                        now.saturating_add(OPENING.saturating_sub(identity.age))
                    } else {
                        now.saturating_sub(identity.age)
                            .max(prev_looked)
                            .saturating_add(OPENING)
                    };
                    self.known.insert(
                        *process,
                        Known {
                            identity,
                            sck_id: None,
                            sck_absent: false,
                            opening_until,
                            asked: now,
                            direct: None,
                            role: None,
                            look: self.look,
                        },
                    );
                    dirty.push(*process);
                }
            } else if let Some(known) = self.known.get_mut(process) {
                known.look = self.look;
            }
        }

        if fresh && self.known.len() > running.len() {
            let look = self.look;
            self.known.retain(|_, known| {
                let keep = known.look == look;
                if !keep && known.direct.is_some() {
                    direct_changed = true;
                }
                keep
            });
        }

        self.classify(list, list_changed, direct_changed, &dirty);
    }

    fn set_sck_ids(&mut self, apps: &[App], list: &List) {
        let named: HashMap<i32, &str> = apps
            .iter()
            .filter(|(_, id)| !id.is_empty())
            .map(|(pid, id)| (*pid, id.as_str()))
            .collect();
        if named.is_empty() {
            return;
        }
        let mut dirty = Vec::new();
        for (process, known) in &mut self.known {
            if let Some(&id) = named.get(&process.pid)
                && known.sck_id.as_deref() != Some(id)
            {
                known.sck_id = Some(id.to_owned());
                dirty.push(*process);
            }
        }
        if !dirty.is_empty() {
            self.classify(list, false, false, &dirty);
        }
    }

    /// Reclassify only `dirty` processes unless the hidden list or the set of
    /// directly matched PIDs changed (which can affect `responsible` helpers).
    fn classify(
        &mut self,
        list: &List,
        list_changed: bool,
        mut direct_changed: bool,
        dirty: &[Process],
    ) {
        if list_changed {
            for known in self.known.values_mut() {
                known.direct = role(&known.identity, known.sck_id.as_deref(), &list.apps);
            }
            direct_changed = true;
        } else {
            for process in dirty {
                if let Some(known) = self.known.get_mut(process) {
                    let next = role(&known.identity, known.sck_id.as_deref(), &list.apps);
                    if next != known.direct {
                        known.direct = next;
                        direct_changed = true;
                    }
                }
            }
        }
        if direct_changed {
            self.direct_by_pid.clear();
            for (process, known) in &self.known {
                if let Some((_, app)) = known.direct {
                    self.direct_by_pid.insert(process.pid, app);
                }
            }
            for known in self.known.values_mut() {
                known.role = known.direct.or_else(|| {
                    self.direct_by_pid
                        .get(&known.identity.responsible)
                        .map(|&app| (Role::Helper, app))
                });
            }
        } else {
            for process in dirty {
                if let Some(known) = self.known.get_mut(process) {
                    known.role = known.direct.or_else(|| {
                        self.direct_by_pid
                            .get(&known.identity.responsible)
                            .map(|&app| (Role::Helper, app))
                    });
                }
            }
        }
    }
}

struct Stream {
    /// The processes its filter names.
    covers: Arc<HashSet<Process>>,
    /// The list it was started for.
    list: u64,
    started: Duration,
    /// It may show a listed app: nothing from it goes out any more.
    burned: bool,
}

struct Held {
    since: Duration,
    app: String,
}

struct State {
    list: Arc<List>,
    streams: BTreeMap<u64, Stream>,
    /// The stream whose pictures go out; older ones are done.
    current: u64,
    next: u64,
    held: Option<Held>,
    /// What went wrong since the last picture.
    trouble: Option<String>,
    /// Since when the last picture may show an app that was hidden after it.
    stale: Option<Duration>,
    /// Black took that picture's place.
    black: bool,
    /// True once a watcher thread (or `Gate::step`) is driving replacements.
    /// Without one, a pre-first-frame stream error must stop the source.
    watched: bool,
    woken: bool,
    closed: bool,
}

impl State {
    /// The streams whose pictures may go out, and what each leaves out.
    fn open(&self) -> Vec<(u64, Arc<HashSet<Process>>)> {
        let open = (self.streams.iter()).filter(|(id, _)| self.usable(**id).is_some());
        open.map(|(id, stream)| (*id, stream.covers.clone()))
            .collect()
    }

    fn usable(&self, stream: u64) -> Option<&Stream> {
        let found = self.streams.get(&stream)?;
        (!self.closed && stream >= self.current && !found.burned).then_some(found)
    }

    fn burn(&mut self, stream: u64, exposed: Exposed, now: Duration) {
        let Some(found) = self.streams.get_mut(&stream) else {
            return;
        };
        found.burned = true;
        if self.usable(self.current).is_none() {
            let app = exposed.app;
            self.held.get_or_insert(Held { since: now, app });
        }
        self.trouble = exposed.why.or(self.trouble.take());
        self.woken = true;
    }
}

/// What would show, and why if it isn't just that it runs.
#[derive(Clone, Default)]
struct Exposed {
    app: String,
    why: Option<String>,
    /// True for a transient window-list failure (such as a closing tooltip or
    /// omitted on-screen window): drop the frame without burning the stream.
    transient: bool,
    /// True when the blocking process is still within [`OPENING`].
    opening: bool,
}

struct Look {
    revision: u64,
    /// Streams transiently held on this look without being burned.
    held: Vec<u64>,
}

enum Build {
    Started,
    Opening,
    Waiting,
}

/// Outcome of [`Gate::check`], run after a frame arrives and before copying.
pub(crate) enum Check {
    /// Safe to prepare and deliver while the hidden list stays at `revision`.
    Ready(u64),
    /// The stream is closed, superseded, or burned.
    Drop,
    /// Transient window-list failure: drop this frame (and any earlier
    /// in-flight frames) without burning the stream.
    Hold,
}

/// Outcome of [`Gate::admit_checked`].
pub(crate) enum Admit {
    /// Delivered; optional `(ms, failed)` hold metric to log outside locks.
    Delivered(Option<(u64, bool)>),
    /// The stream is no longer usable.
    Drop,
    /// The hidden list changed since [`Gate::check`]; check again.
    Retry,
}

/// Emit the hold-duration diagnostic returned by [`Admit::Delivered`] outside
/// the gate and delivery locks.
pub(crate) fn emit_held(held: Option<(u64, bool)>) {
    if let Some((ms, failed)) = held {
        // Which apps run is private: the log only says how long.
        isocast_diagnostics::emit(
            "info",
            "capture",
            "held the picture while a hidden app was left out",
            serde_json::json!({
                "ms": ms,
                "failed": failed,
            }),
        );
    }
}

/// Decides which pictures of a display go out (see the module's text).
pub(crate) struct Gate<W> {
    world: W,
    seen: Mutex<Seen>,
    state: Mutex<State>,
    wake: Condvar,
}

impl<W: World> Gate<W> {
    pub fn new(world: W, apps: Vec<HiddenApp>) -> Self {
        Self {
            world,
            seen: Mutex::default(),
            state: Mutex::new(State {
                list: Arc::new(List { revision: 1, apps }),
                streams: BTreeMap::new(),
                current: 0,
                next: 1,
                held: None,
                trouble: None,
                stale: None,
                black: false,
                watched: false,
                woken: false,
                closed: false,
            }),
            wake: Condvar::new(),
        }
    }

    /// Mark whether a watcher thread is running to replace failed streams.
    pub fn set_watched(&self, watched: bool) {
        lock(&self.state).watched = watched;
    }

    /// Whether [`Gate::close`] has been called.
    pub fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// Take in a stream that hides nothing, the first one.
    pub fn open(&self) -> u64 {
        let mut state = lock(&self.state);
        let list = state.list.revision;
        self.add(&mut state, HashSet::new(), list)
    }

    fn add(&self, state: &mut State, covers: HashSet<Process>, list: u64) -> u64 {
        let id = state.next;
        state.next += 1;
        let stream = Stream {
            covers: Arc::new(covers),
            list,
            started: self.world.now(),
            burned: false,
        };
        state.streams.insert(id, stream);
        id
    }

    /// Change what is hidden. Once this returns, no picture goes out that
    /// may show an app of the new list. Never waits for anything: the engine
    /// calls it between two pictures.
    pub fn set(&self, apps: Vec<HiddenApp>) {
        let mut state = lock(&self.state);
        if state.list.apps == apps {
            return;
        }
        let known = &state.list.apps;
        if apps.iter().any(|app| !known.iter().any(|k| k.is(&app.id))) {
            state.stale.get_or_insert(self.world.now());
        }
        if !apps.is_empty() {
            state.watched = true;
        }
        let revision = state.list.revision + 1;
        state.list = Arc::new(List { revision, apps });
        state.woken = true;
        self.wake.notify_all();
    }

    /// Stop everything: no picture goes out any more.
    pub fn close(&self) {
        lock(&self.state).closed = true;
        self.wake.notify_all();
    }

    /// Whether `stream` can still deliver, before copying its picture.
    pub fn wants(&self, stream: u64) -> bool {
        lock(&self.state).usable(stream).is_some()
    }

    pub fn current(&self) -> u64 {
        lock(&self.state).current
    }

    /// Whether a stream runs that shows no listed app.
    pub fn ready(&self) -> bool {
        let state = lock(&self.state);
        let newest = state.streams.last_key_value();
        newest.is_some_and(|(_, stream)| !stream.burned)
    }

    /// Run the post-arrival process/window check for `stream` outside the
    /// caller's frame lock and before copying any pixels.
    pub fn check(&self, stream: u64) -> Check {
        loop {
            {
                let state = lock(&self.state);
                if state.usable(stream).is_none() {
                    return Check::Drop;
                }
                if state.list.apps.is_empty() {
                    return Check::Ready(state.list.revision);
                }
            }
            // After the picture came: whatever it shows was running.
            let looked = self.look();
            let state = lock(&self.state);
            if state.list.revision != looked.revision {
                continue;
            }
            if state.usable(stream).is_none() {
                return Check::Drop;
            }
            if looked.held.contains(&stream) {
                return Check::Hold;
            }
            return Check::Ready(looked.revision);
        }
    }

    /// Deliver a picture already cleared by [`Gate::check`] at `revision`,
    /// holding `state` across `deliver` so [`Gate::set`] cannot return while
    /// it is on its way.
    pub fn admit_checked(&self, stream: u64, revision: u64, deliver: impl FnOnce()) -> Admit {
        let mut state = lock(&self.state);
        if state.usable(stream).is_none() {
            return Admit::Drop;
        }
        if state.list.revision != revision {
            return Admit::Retry;
        }
        let held = self.went_out(&mut state, stream);
        deliver();
        Admit::Delivered(held)
    }

    /// Hand on a picture `stream` drew, unless it may show a listed app.
    #[cfg(test)]
    pub fn admit(&self, stream: u64, deliver: impl FnOnce()) -> bool {
        let mut deliver = Some(deliver);
        loop {
            let Check::Ready(revision) = self.check(stream) else {
                return false;
            };
            match self.admit_checked(stream, revision, || {
                if let Some(deliver) = deliver.take() {
                    deliver();
                }
            }) {
                Admit::Delivered(held) => {
                    emit_held(held);
                    return true;
                }
                Admit::Drop => return false,
                Admit::Retry => continue,
            }
        }
    }

    fn went_out(&self, state: &mut State, stream: u64) -> Option<(u64, bool)> {
        if stream > state.current {
            state.current = stream;
            state.woken = true;
            self.wake.notify_all();
        }
        (state.stale, state.black) = (None, false);
        let failed = state.trouble.take().is_some();
        state.held.take().map(|held| {
            let ms = self.world.now().saturating_sub(held.since).as_millis() as u64;
            (ms, failed)
        })
    }

    /// Whether the last picture still shows an app that was hidden too long
    /// ago, with no new one to take its place.
    pub fn overdue(&self) -> bool {
        // The watcher may be waiting for a stream to start.
        self.look();
        Self::is_overdue(&lock(&self.state), self.world.now())
    }

    fn is_overdue(state: &State, now: Duration) -> bool {
        let long = |since| now.saturating_sub(since) >= LONG_HOLD;
        !state.closed && state.held.is_some() && state.stale.is_some_and(long)
    }

    /// Hand on black in that picture's place, unless a new one just came.
    pub fn blank(&self, deliver: impl FnOnce()) -> bool {
        let mut state = lock(&self.state);
        let overdue = Self::is_overdue(&state, self.world.now());
        if overdue {
            (state.stale, state.black) = (None, true);
            deliver();
        }
        overdue
    }

    /// Refresh `self.seen` against the current process table, dropping the
    /// `seen` mutex across `processes()` and `identify()` I/O/IPC.
    fn refresh_seen(&self, list: &List) -> Result<MutexGuard<'_, Seen>> {
        let running = self.world.processes()?;
        let now = self.world.now();
        let mut identified = HashMap::new();
        loop {
            let mut seen = lock(&self.seen);
            let to_ask = seen.collect_to_identify(&running, now, &identified);
            if to_ask.is_empty() {
                seen.apply(&running, now, identified, list);
                return Ok(seen);
            }
            drop(seen);
            for process in to_ask {
                let identity = self.world.identify(&process);
                identified.insert(process, identity);
            }
        }
    }

    /// See what runs, and let nothing more out of a stream that may show a
    /// listed app: not only of the newest, for the one before it goes on
    /// until the newest has sent a picture. Returns the list it went by and
    /// any streams transiently held (not burned) on this look.
    fn look(&self) -> Look {
        let (list, open) = {
            let state = lock(&self.state);
            (state.list.clone(), state.open())
        };
        let covers: Vec<&HashSet<Process>> = open.iter().map(|(_, covers)| &**covers).collect();
        let exposed = self.exposed(&list, &covers);
        let mut held = Vec::new();
        if exposed.iter().any(Option::is_some) {
            let mut state = lock(&self.state);
            // Another list judges for itself.
            if state.list.revision == list.revision {
                let now = self.world.now();
                let mut burned = false;
                for ((id, _), exposed) in open.iter().zip(exposed) {
                    let Some(exposed) = exposed else {
                        continue;
                    };
                    if exposed.transient {
                        held.push(*id);
                        if *id == state.current || state.usable(state.current).is_none() {
                            state.held.get_or_insert(Held {
                                since: now,
                                app: exposed.app,
                            });
                            state.trouble = exposed.why.or(state.trouble.take());
                        }
                    } else {
                        state.burn(*id, exposed, now);
                        burned = true;
                    }
                }
                if burned {
                    self.wake.notify_all();
                }
            }
        }
        Look {
            revision: list.revision,
            held,
        }
    }

    /// For each of `streams`, by the processes it leaves out: the first
    /// listed or unidentified app it may show.
    fn exposed(&self, list: &List, streams: &[&HashSet<Process>]) -> Vec<Option<Exposed>> {
        let all = |exposed: Option<Exposed>| vec![exposed; streams.len()];
        if list.apps.is_empty() || streams.is_empty() {
            return all(None);
        }
        let failed = |err: anyhow::Error, transient: bool| Exposed {
            app: app_names(&list.apps),
            why: Some(format!("{err:#}")),
            transient,
            opening: false,
        };
        struct Candidate {
            process: Process,
            role: Role,
            app: Option<usize>,
            opening: bool,
            sck_absent: bool,
        }
        let candidates: Vec<Candidate> = {
            let seen = match self.refresh_seen(list) {
                Ok(seen) => seen,
                Err(err) => return all(Some(failed(err, false))),
            };
            let now = self.world.now();
            seen.known
                .iter()
                .filter_map(|(process, known)| {
                    let (role, app) = match known.role {
                        Some((role, app)) => (role, Some(app)),
                        None => (known.unidentified()?, None),
                    };
                    Some(Candidate {
                        process: *process,
                        role,
                        app,
                        opening: now < known.opening_until,
                        sck_absent: known.sck_absent,
                    })
                })
                .collect()
        };
        let label = |app: Option<usize>, opening: bool| Exposed {
            app: match app {
                Some(app) => list.apps[app].label().to_owned(),
                None => app_names(&list.apps),
            },
            why: None,
            transient: false,
            opening,
        };
        // `self.seen` is released before calling WindowServer IPC.
        let mut all_owners = None;
        let mut onscreen_owners = None;
        let mut exposed = |covers: &HashSet<Process>| {
            let shown = || candidates.iter().filter(|c| !covers.contains(&c.process));
            if let Some(c) = shown().find(|c| c.role == Role::App && c.opening) {
                return Some(label(c.app, true));
            }
            // Check `OptionAll` by default so ordered-out popups are still
            // caught; fall back to `OptionOnScreenOnly` only for PIDs past
            // `OPENING` that already own a window and cannot be named by SCK.
            for c in shown() {
                let owners = if c.sck_absent {
                    onscreen_owners.get_or_insert_with(|| self.world.onscreen_window_owners())
                } else {
                    all_owners.get_or_insert_with(|| self.world.window_owners())
                };
                match owners {
                    Ok(owners) if owners.contains(&c.process.pid) => {
                        return Some(label(c.app, c.opening));
                    }
                    Ok(_) => {}
                    Err(err) => return Some(failed(anyhow::anyhow!("{err:#}"), true)),
                }
            }
            None
        };
        streams.iter().map(|covers| exposed(covers)).collect()
    }

    /// A stream stopped by itself. Whether the source has.
    pub fn stopped(&self, stream: u64, terminal: bool) -> bool {
        let mut state = lock(&self.state);
        if state.closed {
            return false;
        }
        let usable = state.usable(stream).is_some();
        let shown = stream == state.current && usable;
        if shown || terminal {
            return true;
        }
        // Without a watcher thread (e.g. `hidden_apps` empty), nothing can
        // replace a stream that failed before its first frame.
        if !state.watched && usable {
            let has_other = state
                .streams
                .keys()
                .any(|&id| id != stream && state.usable(id).is_some());
            if !has_other {
                return true;
            }
        }
        // One that was starting: another takes its place.
        state.burn(stream, Exposed::default(), self.world.now());
        self.wake.notify_all();
        false
    }

    /// Bring the streams in line with the list and what runs. How long until
    /// the next look, or `None` while nothing is hidden.
    pub fn step(&self, screen: &impl Screen) -> Option<Duration> {
        let list = {
            let mut state = lock(&self.state);
            state.watched = true;
            state.woken = false;
            if state.closed {
                return None;
            }
            state.list.clone()
        };
        let next = if !self.needs_stream(&list) {
            (!list.apps.is_empty()).then_some(WATCH)
        } else {
            match self.build(screen, &list) {
                Ok(Build::Started) => Some(WATCH),
                Ok(Build::Opening) => Some(OPENING_RETRY),
                Ok(Build::Waiting) => Some(FAILED_RETRY),
                Err(err) => {
                    lock(&self.state).trouble = Some(format!("{err:#}"));
                    Some(FAILED_RETRY)
                }
            }
        };
        // Last, so stopping one never makes a new one wait.
        let kept: Option<Vec<u64>> = {
            let mut state = lock(&self.state);
            let (current, before) = (state.current, state.streams.len());
            (state.streams).retain(|id, stream| *id >= current && !stream.burned);
            (state.streams.len() < before).then(|| state.streams.keys().copied().collect())
        };
        if let Some(kept) = kept {
            screen.keep(&kept);
        }
        next
    }

    /// Whether the newest stream may show a listed app, leaves out one that
    /// isn't listed any more, or never sent a picture.
    fn needs_stream(&self, list: &List) -> bool {
        self.look();
        let (id, covers, made_for) = {
            let state = lock(&self.state);
            match state.streams.last_key_value() {
                Some((id, stream)) if !stream.burned => (*id, stream.covers.clone(), stream.list),
                _ => return true,
            }
        };
        let surplus = made_for != list.revision && {
            let seen = lock(&self.seen);
            let listed = |p: &Process| seen.known.get(p).is_some_and(|k| k.role.is_some());
            match list.apps.is_empty() {
                true => !covers.is_empty(),
                false => (covers.iter()).any(|p| seen.known.contains_key(p) && !listed(p)),
            }
        };
        let now = self.world.now();
        let mut state = lock(&self.state);
        let current = state.current;
        let Some(stream) = state.streams.get_mut(&id) else {
            return true;
        };
        let silent = id > current && now.saturating_sub(stream.started) > FIRST_PICTURE;
        if !surplus {
            stream.list = list.revision;
        }
        if silent {
            let exposed = Exposed {
                why: Some("the screen sent no picture".into()),
                ..Exposed::default()
            };
            state.burn(id, exposed, now);
        }
        silent || surplus
    }

    /// Start a stream that leaves out every listed app that runs. Returns
    /// `Opening` or `Waiting` (backed off with `trouble` set) if a blocking
    /// process isn't listed by ScreenCaptureKit yet.
    fn build(&self, screen: &impl Screen, list: &List) -> Result<Build> {
        let (content, apps) = screen.content()?;
        let mut covers = HashSet::new();
        if !list.apps.is_empty() {
            let present: HashSet<i32> = apps.iter().map(|(pid, _)| *pid).collect();
            let absent_old = {
                let mut seen = self.refresh_seen(list)?;
                // ScreenCaptureKit may know a guarded/nameless bundle's id; keep
                // it in `Known::sck_id` so later `identify` calls preserve it.
                seen.set_sck_ids(&apps, list);
                let now = self.world.now();
                let mut absent_old = Vec::new();
                for (process, known) in &mut seen.known {
                    if present.contains(&process.pid) {
                        known.sck_absent = false;
                        if known.role.is_some() {
                            covers.insert(*process);
                        }
                    } else if !known.sck_absent
                        && now >= known.opening_until
                        && (known.role.is_some() || known.unidentified().is_some())
                    {
                        absent_old.push(*process);
                    }
                }
                absent_old
            };
            // Only mark a PID unnameable when it already owns a window yet SCK
            // omits it; a windowless background app stays on `OptionAll`.
            if !absent_old.is_empty()
                && let Ok(all_owners) = self.world.window_owners()
            {
                let mut seen = lock(&self.seen);
                for process in absent_old {
                    if all_owners.contains(&process.pid)
                        && let Some(known) = seen.known.get_mut(&process)
                    {
                        known.sck_absent = true;
                    }
                }
            }
        }
        // One that isn't there can't be named. Look before starting a stream
        // that would show it.
        if let Some(exposed) = self.exposed(list, &[&covers]).remove(0) {
            if let Some(why) = exposed.why {
                bail!(why);
            }
            if exposed.opening {
                return Ok(Build::Opening);
            }
            lock(&self.state).trouble =
                Some("ScreenCaptureKit does not list its process yet".into());
            return Ok(Build::Waiting);
        }
        let hide: Vec<i32> = covers.iter().map(|process| process.pid).collect();
        let id = {
            let mut state = lock(&self.state);
            if state.closed {
                return Ok(Build::Started);
            }
            self.add(&mut state, covers, list.revision)
        };
        let started = screen.start(id, &content, &hide);
        if started.is_err() {
            lock(&self.state).streams.remove(&id);
        }
        started.map(|()| Build::Started)
    }

    /// Wait for the next look, or until something changes. False once closed.
    pub fn wait(&self, next: Option<Duration>) -> bool {
        let mut state = lock(&self.state);
        if !state.closed && !state.woken {
            state = match next {
                Some(next) => {
                    self.wake
                        .wait_timeout(state, next)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
        !state.closed
    }

    /// What the source says while it holds its last picture.
    pub fn note(&self) -> Option<String> {
        let state = lock(&self.state);
        let held = state.held.as_ref()?;
        let app = match held.app.as_str() {
            "" => "a hidden app",
            app => app,
        };
        if self.world.now().saturating_sub(held.since) < LONG_HOLD {
            return Some(format!("{HOLDING_PICTURE} until {app} is left out"));
        }
        let why = state.trouble.as_ref().map(|why| format!(": {why}"));
        let shows = match state.black {
            true => SHOWING_BLACK,
            false => STILL_HOLDING_PICTURE,
        };
        Some(format!(
            "{shows}, because {app} can't be left out yet{}",
            why.unwrap_or_default()
        ))
    }

    /// Why nothing could start, for a source that is opening.
    pub fn trouble(&self) -> Option<String> {
        lock(&self.state).trouble.clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
}

type BundleCache = HashMap<PathBuf, (FileStamp, Option<String>)>;

/// This Mac.
pub(crate) struct Mac {
    began: Instant,
    table: Mutex<Vec<u8>>,
    /// Who owns each window. A window keeps its id and owner while it exists.
    windows: Mutex<HashMap<u32, i32>>,
    /// Same cache scoped to `OptionOnScreenOnly` so pruning it never evicts
    /// cached offscreen window owners from `windows`.
    onscreen_windows: Mutex<HashMap<u32, i32>>,
    /// Cached `Info.plist` bundle identifiers keyed by bundle folder path and
    /// validated against the plist's `(dev, ino, mtime)`.
    bundles: Mutex<BundleCache>,
}

impl Mac {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            table: Mutex::default(),
            windows: Mutex::default(),
            onscreen_windows: Mutex::default(),
            bundles: Mutex::default(),
        }
    }

    fn cached_bundle_id(&self, folder: &Path) -> Option<String> {
        let stamp = std::fs::metadata(folder.join("Contents/Info.plist"))
            .or_else(|_| std::fs::metadata(folder.join("Info.plist")))
            .ok()
            .map(|meta| FileStamp::of(&meta));
        if let Some(stamp) = stamp
            && let Some((cached_stamp, id)) = lock(&self.bundles).get(folder)
            && *cached_stamp == stamp
        {
            return id.clone();
        }
        let id = bundle_id(folder);
        if let Some(stamp) = stamp {
            let mut cache = lock(&self.bundles);
            if cache.len() >= MAX_BUNDLE_CACHE {
                cache.clear();
            }
            cache.insert(folder.to_path_buf(), (stamp, id.clone()));
        }
        id
    }
}

/// `struct kinfo_proc` (sys/sysctl.h), which `ps` reads too: its size and
/// where its fields are. The same on every 64-bit macOS (`libc` does not
/// expose `kinfo_proc` on Apple targets).
mod kinfo {
    pub const SIZE: usize = 648;
    pub const STARTED: usize = 0;
    pub const STATE: usize = 36;
    pub const PID: usize = 40;
    pub const NAME: usize = 243;
    pub const PPID: usize = 560;
    pub const ZOMBIE: u8 = 5;
}

pub(crate) fn read_processes(table: &mut Vec<u8>) -> Result<Vec<Process>> {
    let mut query = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // More may start between asking for the size and reading.
    for _ in 0..8 {
        let mut size = table.len();
        // Pass NULL (never a dangling `Vec::as_mut_ptr()`) when querying size.
        let out = if table.is_empty() {
            std::ptr::null_mut()
        } else {
            table.as_mut_ptr().cast()
        };
        // SAFETY: `out` is either NULL with `size == 0` (size query) or points
        // to `size` writable bytes; the kernel writes at most `size` bytes.
        let status = unsafe {
            libc::sysctl(
                query.as_mut_ptr(),
                query.len() as u32,
                out,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status == 0 && size > 0 && size < table.len() {
            let found = table[..size].as_chunks::<{ kinfo::SIZE }>().0;
            let found = found.iter().map(|entry| {
                let secs = i64::from_ne_bytes(
                    entry[kinfo::STARTED..kinfo::STARTED + 8]
                        .try_into()
                        .unwrap(),
                )
                .max(0) as u64;
                let int = |at: usize| i32::from_ne_bytes(entry[at..at + 4].try_into().unwrap());
                let process = Process {
                    pid: int(kinfo::PID),
                    ppid: int(kinfo::PPID),
                    started: secs
                        .saturating_mul(1_000_000)
                        .saturating_add(int(kinfo::STARTED + 8).max(0) as u64),
                    name: entry[kinfo::NAME..kinfo::NAME + 17].try_into().unwrap(),
                };
                (process, entry[kinfo::STATE])
            });
            return Ok(found
                .filter(|(process, state)| process.pid > 0 && *state != kinfo::ZOMBIE)
                .map(|(process, _)| process)
                .collect());
        }
        let error = std::io::Error::last_os_error();
        if status != 0 && error.raw_os_error() != Some(libc::ENOMEM) {
            return Err(error).context("the running apps can't be listed");
        }
        let grown = (table.len().saturating_mul(3) / 2)
            .max(size.saturating_mul(3) / 2)
            .max(1024 * kinfo::SIZE);
        table.resize(grown, 0);
    }
    bail!("the running apps can't be listed")
}

/// The file process `pid` runs.
fn executable(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer and its size match.
    let n = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    (n > 0).then(|| Path::new(std::ffi::OsStr::from_bytes(&buffer[..n as usize])).to_owned())
}

fn cached_home() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = isocast_protocol::api::home_folder();
        (!home.as_os_str().is_empty()).then_some(home)
    })
    .as_deref()
}

/// Folders where reading a file can make macOS ask for permission.
fn guarded(path: &Path) -> bool {
    path.starts_with("/Volumes")
        || cached_home().is_some_and(|home| {
            path.strip_prefix(home).is_ok_and(|rest| {
                [
                    "Desktop",
                    "Documents",
                    "Downloads",
                    "Library/Mobile Documents",
                    "Library/CloudStorage",
                ]
                .iter()
                .any(|folder| rest.starts_with(folder))
            })
        })
}

fn running_id(pid: i32) -> Option<String> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    Some(app.bundleIdentifier()?.to_string())
}

fn bundle_id(path: &Path) -> Option<String> {
    let bundle = NSBundle::bundleWithPath(&NSString::from_str(path.to_str()?))?;
    Some(bundle.bundleIdentifier()?.to_string())
}

impl World for Mac {
    fn processes(&self) -> Result<Vec<Process>> {
        read_processes(&mut lock(&self.table))
    }

    fn identify(&self, process: &Process) -> Identity {
        autoreleasepool(|_| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let age = now.saturating_sub(Duration::from_micros(process.started));
            let pid = process.pid;
            let path = executable(pid);
            let missing_path = path.is_none();
            let mut settled = true;
            let mut unknown_path = false;
            let mut bundles: Vec<Bundle> = path
                .iter()
                .flat_map(|path| path.ancestors().skip(1))
                .filter_map(|folder| {
                    let kind = folder.extension()?.to_str()?;
                    let app = kind.eq_ignore_ascii_case("app");
                    if !app && !["xpc", "appex", "bundle"].contains(&kind) {
                        return None;
                    }
                    let id = match guarded(folder) {
                        true => None,
                        false => self.cached_bundle_id(folder),
                    };
                    Some(Bundle {
                        id,
                        name: folder.file_stem()?.to_string_lossy().into_owned(),
                        app,
                    })
                })
                .collect();
            // An app that is a script runs as its shell, a guarded one can't be
            // read, and `proc_pidpath` can fail transiently. Ask LaunchServices
            // and keep retrying missing paths (even when `ppid != 1`) and
            // nameless `.app` bundles; stop polling standalone non-`.app`
            // bundles and plain launchd daemons once past `OPENING`.
            let nameless_nearest = bundles.first().is_some_and(|bundle| bundle.id.is_none());
            let nameless_app = bundles
                .first()
                .is_some_and(|bundle| bundle.app && bundle.id.is_none());
            if missing_path || nameless_nearest || (bundles.is_empty() && process.ppid == 1) {
                match running_id(pid) {
                    Some(id) => {
                        let id = Some(id);
                        match bundles.first_mut() {
                            Some(nearest) => nearest.id = id,
                            None => bundles.push(Bundle {
                                id,
                                name: String::new(),
                                app: true,
                            }),
                        }
                    }
                    None => {
                        unknown_path = missing_path;
                        settled = !missing_path && !nameless_app && age > OPENING;
                    }
                }
            }
            Identity {
                bundles,
                responsible: crate::tap::responsible(pid),
                age,
                settled,
                unknown_path,
            }
        })
    }

    fn window_owners(&self) -> Result<HashSet<i32>> {
        owners(
            &mut lock(&self.windows),
            || window_ids(CGWindowListOption::OptionAll),
            owners_of,
        )
    }

    fn onscreen_window_owners(&self) -> Result<HashSet<i32>> {
        owners(
            &mut lock(&self.onscreen_windows),
            || window_ids(CGWindowListOption::OptionOnScreenOnly),
            owners_of,
        )
    }

    fn now(&self) -> Duration {
        self.began.elapsed()
    }
}

/// Who owns the windows `list` gives. `known` remembers whom `ask` named;
/// fails closed if `ask` errors, a window closes before it can be described,
/// or a still-present window is omitted (without caching it as ownerless, so
/// the next look asks again).
pub(crate) fn owners(
    known: &mut HashMap<u32, i32>,
    list: impl Fn() -> Result<HashSet<u32>>,
    ask: impl Fn(&[u32]) -> Result<HashMap<u32, i32>>,
) -> Result<HashSet<i32>> {
    let ids = list()?;
    let mut missing: Vec<u32> = ids
        .iter()
        .copied()
        .filter(|id| !known.contains_key(id))
        .collect();
    if !missing.is_empty() {
        known.extend(ask(&missing)?);
        missing.retain(|id| !known.contains_key(id));
    }
    if known.len() > ids.len() {
        known.retain(|id, _| ids.contains(id));
    }
    if !missing.is_empty() {
        let after = list()?;
        if missing.iter().any(|id| !after.contains(id)) {
            bail!("a window closed before it could be checked");
        }
        bail!("a window could not be checked yet");
    }
    Ok(ids.iter().filter_map(|id| known.get(id)).copied().collect())
}

/// Window ids matching `option`. The array holds bare numbers.
fn window_ids(option: CGWindowListOption) -> Result<HashSet<u32>> {
    let list = CGWindowListCreate(option, 0).context("the open windows can't be listed")?;
    let ids = (0..list.count())
        // SAFETY: the index is within the array, whose values are window ids
        // and not pointers.
        .map(|at| unsafe { list.value_at_index(at) } as usize as u32)
        .collect();
    Ok(ids)
}

fn owners_of(ids: &[u32]) -> Result<HashMap<u32, i32>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let values: Vec<*const c_void> = ids.iter().map(|id| *id as usize as *const c_void).collect();
    // SAFETY: without callbacks the array only keeps the numbers.
    let array = unsafe {
        CFArray::new(
            None,
            values.as_ptr().cast_mut(),
            values.len() as isize,
            std::ptr::null(),
        )
    }
    .context("the open windows can't be queried")?;
    // SAFETY: the array holds window ids, as this function takes them.
    let found = unsafe { CGWindowListCreateDescriptionFromArray(Some(&array)) }
        .context("the open windows can't be described")?;
    // SAFETY: it holds dictionaries with string keys, and the values of the
    // two keys read here are numbers.
    let found: CFRetained<CFArray<CFDictionary<CFString, CFNumber>>> =
        unsafe { CFRetained::cast_unchecked(found) };
    Ok(found
        .iter()
        .filter_map(|window| {
            // SAFETY: exported constants.
            let (id, owner) =
                unsafe { (window.get(kCGWindowNumber), window.get(kCGWindowOwnerPID)) };
            Some((id?.as_i64()? as u32, owner?.as_i64()? as i32))
        })
        .collect())
}

/// Parts of macOS that show things of other apps, worth hiding themselves.
const SYSTEM: [&str; 3] = [
    "com.apple.notificationcenterui",
    "com.apple.controlcenter",
    "com.apple.Spotlight",
];

/// The running apps someone might leave out: those with windows of their
/// own, menu bar apps, and what shows notifications.
pub(crate) fn running_apps() -> Vec<HiddenApp> {
    autoreleasepool(|_| running_apps_in_pool())
}

fn running_apps_in_pool() -> Vec<HiddenApp> {
    let mut apps: Vec<HiddenApp> = NSWorkspace::sharedWorkspace()
        .runningApplications()
        .iter()
        .filter_map(|app| {
            let id = app.bundleIdentifier()?.to_string();
            let system = || {
                let path = app.bundleURL().and_then(|url| url.path());
                path.is_some_and(|path| path.to_string().starts_with("/System/"))
            };
            let wanted = match app.activationPolicy() {
                NSApplicationActivationPolicy::Regular => true,
                NSApplicationActivationPolicy::Accessory => {
                    SYSTEM.contains(&id.as_str()) || !system()
                }
                _ => SYSTEM.contains(&id.as_str()),
            };
            let name = app.localizedName().map(|name| name.to_string());
            (wanted && HiddenApp::is_id(&id)).then(|| HiddenApp {
                id,
                name: name.unwrap_or_default(),
            })
        })
        .collect();
    apps.sort_by_key(|app| (app.label().to_lowercase(), app.id.clone()));
    apps.dedup_by(|a, b| a.is(&b.id));
    apps
}

fn app_at(path: &Path) -> Option<HiddenApp> {
    let bundle = NSBundle::bundleWithPath(&NSString::from_str(path.to_str()?))?;
    let id = bundle.bundleIdentifier()?.to_string();
    if !HiddenApp::is_id(&id) {
        return None;
    }
    let info_name = |key: &str| {
        bundle
            .objectForInfoDictionaryKey(&NSString::from_str(key))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .filter(|value| !value.trim().is_empty())
    };
    let name = info_name("CFBundleDisplayName")
        .or_else(|| info_name("CFBundleName"))
        .or_else(|| Some(path.file_stem()?.to_string_lossy().into_owned()))?;
    Some(HiddenApp { id, name })
}

/// The app `query` names: a bundle id, a running or installed app's name, or
/// the path of its `.app`.
pub(crate) fn find_app(query: &str) -> Result<HiddenApp> {
    autoreleasepool(|_| find_app_in_pool(query))
}

fn find_app_in_pool(query: &str) -> Result<HiddenApp> {
    let query = query.trim();
    if query.contains('/') {
        return app_at(Path::new(query))
            .with_context(|| format!("app: there is no app with a bundle id at {query:?}"));
    }
    let running = running_apps();
    let named = |app: &&HiddenApp| app.is(query) || app.name.eq_ignore_ascii_case(query);
    if let Some(app) = running.iter().find(named) {
        return Ok(app.clone());
    }
    let mut folders: Vec<PathBuf> = [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        "/System/Applications/Utilities",
        "/System/Library/CoreServices",
    ]
    .map(PathBuf::from)
    .to_vec();
    folders.extend(cached_home().map(|home| home.join("Applications")));
    let file = format!("{}.app", query.trim_end_matches(".app"));
    if let Some(app) = folders
        .iter()
        .find_map(|folder| app_at(&folder.join(&file)))
    {
        return Ok(app);
    }
    if query.contains('.') && HiddenApp::is_id(query) {
        let installed = NSWorkspace::sharedWorkspace()
            .URLForApplicationWithBundleIdentifier(&NSString::from_str(query))
            .and_then(|url| url.path())
            .and_then(|path| app_at(Path::new(&path.to_string())))
            .filter(|app| app.is(query));
        // One that isn't installed is hidden once it is.
        return Ok(installed.unwrap_or_else(|| HiddenApp {
            id: query.to_owned(),
            name: String::new(),
        }));
    }
    bail!(
        "app: no app is named {query:?}; give its bundle id (like com.apple.MobileSMS) or the \
         path of its .app, or one that runs: {}",
        (running.iter().map(HiddenApp::label))
            .collect::<Vec<_>>()
            .join(", ")
    )
}
