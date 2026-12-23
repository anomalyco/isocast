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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use isocast_protocol::api::{HOLDING_PICTURE, SHOWING_BLACK, STILL_HOLDING_PICTURE};
use isocast_protocol::{HiddenApp, app_names};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_graphics::{
    CGWindowListCreate, CGWindowListCreateDescriptionFromArray, CGWindowListOption,
    kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSBundle, NSString};
use parking_lot::{Condvar, Mutex};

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

/// One run of a program. The name is in it because a process can become
/// another program without a new id (`exec`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Process {
    pub pid: i32,
    /// When it started, in microseconds since 1970.
    pub started: u64,
    pub name: [u8; 17],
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
}

/// What the gate asks the Mac.
pub(crate) trait World: Send + Sync {
    /// Every process running now.
    fn processes(&self) -> Result<Vec<Process>>;
    fn identify(&self, process: &Process) -> Identity;
    /// The processes that own a window now, on screen or not.
    fn window_owners(&self) -> Result<HashSet<i32>>;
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
            None => self.name.eq_ignore_ascii_case(&app.name),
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

/// What `identity` is of the first of `apps` it belongs to.
fn role(identity: &Identity, apps: &[HiddenApp]) -> Option<(Role, usize)> {
    apps.iter().enumerate().find_map(|(at, app)| {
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
    })
}

struct List {
    revision: u64,
    apps: Vec<HiddenApp>,
}

struct Known {
    identity: Identity,
    /// When it started, on the gate's clock. One that wasn't there at the
    /// last look became what it is since then.
    since: Duration,
    /// When it was last asked what it is.
    asked: Duration,
    role: Option<(Role, usize)>,
    look: u64,
}

/// Every process the gate has seen that still runs.
#[derive(Default)]
struct Seen {
    known: HashMap<Process, Known>,
    list: u64,
    look: u64,
    looked: Duration,
}

impl Seen {
    fn update(&mut self, world: &impl World, list: &List) -> Result<()> {
        let running = world.processes()?;
        let now = world.now();
        let looked = std::mem::replace(&mut self.looked, now);
        self.look += 1;
        let mut changed = self.list != list.revision;
        self.list = list.revision;
        let mut asked = false;
        for process in &running {
            let known = self.known.get_mut(process);
            if let Some(known) = known {
                known.look = self.look;
                // One of the old ones at a time: asking takes a while.
                let old = now.saturating_sub(known.since) >= OPENING;
                let waits = asked || now.saturating_sub(known.asked) < NAMELESS_RETRY;
                if !known.identity.settled && !(old && waits) {
                    asked |= old;
                    let identity = world.identify(process);
                    changed |= identity.bundles != known.identity.bundles;
                    (known.identity, known.asked) = (identity, now);
                }
                continue;
            }
            let identity = world.identify(process);
            let known = Known {
                since: now.saturating_sub(identity.age).max(looked),
                asked: now,
                identity,
                role: None,
                look: self.look,
            };
            self.known.insert(*process, known);
            changed = true;
        }
        if self.known.len() > running.len() {
            self.known.retain(|_, known| known.look == self.look);
        }
        if changed {
            let mut roles = HashMap::new();
            for (process, known) in &mut self.known {
                known.role = role(&known.identity, &list.apps);
                roles.extend(known.role.map(|(_, app)| (process.pid, app)));
            }
            for known in self.known.values_mut().filter(|k| k.role.is_none()) {
                let app = roles.get(&known.identity.responsible);
                known.role = app.map(|app| (Role::Helper, *app));
            }
        }
        Ok(())
    }

    fn listed(&self) -> impl Iterator<Item = (&Process, &Known, Role, usize)> {
        self.known
            .iter()
            .filter_map(|(p, known)| known.role.map(|(role, app)| (p, known, role, app)))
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
                woken: false,
                closed: false,
            }),
            wake: Condvar::new(),
        }
    }

    /// Take in a stream that hides nothing, the first one.
    pub fn open(&self) -> u64 {
        let mut state = self.state.lock();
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
        let mut state = self.state.lock();
        if state.list.apps == apps {
            return;
        }
        let known = &state.list.apps;
        if apps.iter().any(|app| !known.iter().any(|k| k.is(&app.id))) {
            state.stale.get_or_insert(self.world.now());
        }
        let revision = state.list.revision + 1;
        state.list = Arc::new(List { revision, apps });
        state.woken = true;
        self.wake.notify_all();
    }

    /// Stop everything: no picture goes out any more.
    pub fn close(&self) {
        self.state.lock().closed = true;
        self.wake.notify_all();
    }

    /// Whether `stream` can still deliver, before copying its picture.
    pub fn wants(&self, stream: u64) -> bool {
        self.state.lock().usable(stream).is_some()
    }

    pub fn current(&self) -> u64 {
        self.state.lock().current
    }

    /// Whether a stream runs that shows no listed app.
    pub fn ready(&self) -> bool {
        let state = self.state.lock();
        let newest = state.streams.last_key_value();
        newest.is_some_and(|(_, stream)| !stream.burned)
    }

    /// Hand on a picture `stream` drew, unless it may show a listed app.
    pub fn admit(&self, stream: u64, deliver: impl FnOnce()) -> bool {
        loop {
            {
                let mut state = self.state.lock();
                if state.usable(stream).is_none() {
                    return false;
                }
                if state.list.apps.is_empty() {
                    self.went_out(&mut state, stream);
                    deliver();
                    return true;
                }
            }
            // After the picture came: whatever it shows was running.
            let seen = self.look();
            let mut state = self.state.lock();
            if state.list.revision != seen {
                continue;
            }
            if state.usable(stream).is_none() {
                return false;
            }
            self.went_out(&mut state, stream);
            // Under the lock, so `set` can't return while it is on its way.
            deliver();
            return true;
        }
    }

    fn went_out(&self, state: &mut State, stream: u64) {
        if stream > state.current {
            state.current = stream;
            state.woken = true;
            self.wake.notify_all();
        }
        (state.stale, state.black) = (None, false);
        let failed = state.trouble.take().is_some();
        if let Some(held) = state.held.take() {
            // Which apps run is private: the log only says how long.
            isocast_diagnostics::emit(
                "info",
                "capture",
                "held the picture while a hidden app was left out",
                serde_json::json!({
                    "ms": (self.world.now().saturating_sub(held.since)).as_millis() as u64,
                    "failed": failed,
                }),
            );
        }
    }

    /// Whether the last picture still shows an app that was hidden too long
    /// ago, with no new one to take its place.
    pub fn overdue(&self) -> bool {
        // The watcher may be waiting for a stream to start.
        self.look();
        Self::is_overdue(&self.state.lock(), self.world.now())
    }

    fn is_overdue(state: &State, now: Duration) -> bool {
        let long = |since| now.saturating_sub(since) >= LONG_HOLD;
        !state.closed && state.held.is_some() && state.stale.is_some_and(long)
    }

    /// Hand on black in that picture's place, unless a new one just came.
    pub fn blank(&self, deliver: impl FnOnce()) -> bool {
        let mut state = self.state.lock();
        let overdue = Self::is_overdue(&state, self.world.now());
        if overdue {
            (state.stale, state.black) = (None, true);
            deliver();
        }
        overdue
    }

    /// See what runs, and let nothing more out of a stream that may show a
    /// listed app: not only of the newest, for the one before it goes on
    /// until the newest has sent a picture. Returns the list it went by.
    fn look(&self) -> u64 {
        let (list, open) = {
            let state = self.state.lock();
            (state.list.clone(), state.open())
        };
        let covers: Vec<&HashSet<Process>> = open.iter().map(|(_, covers)| &**covers).collect();
        let exposed = self.exposed(&list, &covers);
        if exposed.iter().any(Option::is_some) {
            let mut state = self.state.lock();
            // Another list judges for itself.
            if state.list.revision == list.revision {
                let now = self.world.now();
                for ((id, _), exposed) in open.iter().zip(exposed) {
                    if let Some(exposed) = exposed {
                        state.burn(*id, exposed, now);
                    }
                }
                self.wake.notify_all();
            }
        }
        list.revision
    }

    /// For each of `streams`, by the processes it leaves out: the first
    /// listed app it may show.
    fn exposed(&self, list: &List, streams: &[&HashSet<Process>]) -> Vec<Option<Exposed>> {
        let all = |exposed: Option<Exposed>| vec![exposed; streams.len()];
        if list.apps.is_empty() || streams.is_empty() {
            return all(None);
        }
        let failed = |err: anyhow::Error| Exposed {
            app: app_names(&list.apps),
            why: Some(format!("{err:#}")),
        };
        let mut seen = self.seen.lock();
        if let Err(err) = seen.update(&self.world, list) {
            return all(Some(failed(err)));
        }
        let now = self.world.now();
        let label = |app: usize| Exposed {
            app: list.apps[app].label().to_owned(),
            why: None,
        };
        let mut owners = None;
        let mut exposed = |covers: &HashSet<Process>| {
            let shown = || {
                seen.listed()
                    .filter(|(process, ..)| !covers.contains(process))
            };
            let opening = |known: &Known| now.saturating_sub(known.since) < OPENING;
            if let Some((.., app)) =
                shown().find(|(_, known, role, _)| *role == Role::App && opening(known))
            {
                return Some(label(app));
            }
            // The rest matter once they own a window.
            shown().next()?;
            match owners.get_or_insert_with(|| self.world.window_owners()) {
                Ok(owners) => shown()
                    .find(|(process, ..)| owners.contains(&process.pid))
                    .map(|(.., app)| label(app)),
                Err(err) => Some(failed(anyhow::anyhow!("{err:#}"))),
            }
        };
        streams.iter().map(|covers| exposed(covers)).collect()
    }

    /// A stream stopped by itself. Whether the source has.
    pub fn stopped(&self, stream: u64, by_user: bool) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        let shown = stream == state.current && state.usable(stream).is_some();
        if shown || by_user {
            return true;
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
            let mut state = self.state.lock();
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
                Ok(true) => Some(WATCH),
                Ok(false) => Some(OPENING_RETRY),
                Err(err) => {
                    self.state.lock().trouble = Some(format!("{err:#}"));
                    Some(FAILED_RETRY)
                }
            }
        };
        // Last, so stopping one never makes a new one wait.
        let kept: Option<Vec<u64>> = {
            let mut state = self.state.lock();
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
            let state = self.state.lock();
            match state.streams.last_key_value() {
                Some((id, stream)) if !stream.burned => (*id, stream.covers.clone(), stream.list),
                _ => return true,
            }
        };
        let surplus = made_for != list.revision && {
            let seen = self.seen.lock();
            let listed = |p: &Process| seen.known.get(p).is_some_and(|k| k.role.is_some());
            match list.apps.is_empty() {
                true => !covers.is_empty(),
                false => (covers.iter()).any(|p| seen.known.contains_key(p) && !listed(p)),
            }
        };
        let now = self.world.now();
        let mut state = self.state.lock();
        let current = state.current;
        let Some(stream) = state.streams.get_mut(&id) else {
            return true;
        };
        let silent = id > current && now.saturating_sub(stream.started) > FIRST_PICTURE;
        if !surplus {
            stream.list = list.revision;
        }
        if silent {
            let why = Some("the screen sent no picture".into());
            let app = String::new();
            state.burn(id, Exposed { app, why }, now);
        }
        silent || surplus
    }

    /// Start a stream that leaves out every listed app that runs. False if
    /// one can't be named yet: it is still opening.
    fn build(&self, screen: &impl Screen, list: &List) -> Result<bool> {
        let (content, apps) = screen.content()?;
        let mut covers = HashSet::new();
        if !list.apps.is_empty() {
            let mut seen = self.seen.lock();
            seen.update(&self.world, list)?;
            let named: HashMap<i32, &str> = apps.iter().map(|(p, id)| (*p, id.as_str())).collect();
            for (process, known) in &mut seen.known {
                let Some(id) = named.get(&process.pid) else {
                    continue;
                };
                // ScreenCaptureKit knows it by a listed id, and its file
                // doesn't: believe both.
                if known.role.is_none()
                    && let Some(app) = list.apps.iter().position(|app| belongs(app, id))
                {
                    known.role = Some((Role::App, app));
                    known.identity.bundles.push(Bundle {
                        id: Some((*id).to_owned()),
                        name: String::new(),
                        app: true,
                    });
                }
                if known.role.is_some() {
                    covers.insert(*process);
                }
            }
        }
        // One that isn't there can't be named. Look before starting a stream
        // that would show it.
        if let Some(exposed) = self.exposed(list, &[&covers]).remove(0) {
            if let Some(why) = exposed.why {
                bail!(why);
            }
            return Ok(false);
        }
        let hide: Vec<i32> = covers.iter().map(|process| process.pid).collect();
        let id = {
            let mut state = self.state.lock();
            if state.closed {
                return Ok(true);
            }
            self.add(&mut state, covers, list.revision)
        };
        let started = screen.start(id, &content, &hide);
        if started.is_err() {
            self.state.lock().streams.remove(&id);
        }
        started.map(|()| true)
    }

    /// Wait for the next look, or until something changes. False once closed.
    pub fn wait(&self, next: Option<Duration>) -> bool {
        let mut state = self.state.lock();
        if !state.closed && !state.woken {
            match next {
                Some(next) => {
                    self.wake.wait_for(&mut state, next);
                }
                None => self.wake.wait(&mut state),
            }
        }
        !state.closed
    }

    /// What the source says while it holds its last picture.
    pub fn note(&self) -> Option<String> {
        let state = self.state.lock();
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
        self.state.lock().trouble.clone()
    }
}

/// This Mac.
pub(crate) struct Mac {
    began: Instant,
    table: Mutex<Vec<u8>>,
    /// Who owns each window. A window keeps its id and owner while it exists.
    windows: Mutex<HashMap<u32, i32>>,
}

impl Mac {
    pub fn new() -> Self {
        Self {
            began: Instant::now(),
            table: Mutex::default(),
            windows: Mutex::default(),
        }
    }
}

/// `struct kinfo_proc` (sys/sysctl.h), which `ps` reads too: its size and
/// where its fields are. The same on every 64-bit macOS.
mod kinfo {
    pub const SIZE: usize = 648;
    pub const STARTED: usize = 0;
    pub const STATE: usize = 36;
    pub const PID: usize = 40;
    pub const NAME: usize = 243;
    pub const ZOMBIE: u8 = 5;
}

fn read_processes(table: &mut Vec<u8>) -> Result<Vec<Process>> {
    let mut query = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // More may start between asking for the size and reading.
    for _ in 0..8 {
        let mut size = table.len();
        // SAFETY: `size` is the buffer's length, and the kernel writes at
        // most that much.
        let status = unsafe {
            libc::sysctl(
                query.as_mut_ptr(),
                query.len() as u32,
                table.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status == 0 && size > 0 && size < table.len() {
            let found = table[..size].as_chunks::<{ kinfo::SIZE }>().0;
            let found = found.iter().map(|entry| {
                let long = |at: usize| u64::from_ne_bytes(entry[at..at + 8].try_into().unwrap());
                let int = |at: usize| i32::from_ne_bytes(entry[at..at + 4].try_into().unwrap());
                let process = Process {
                    pid: int(kinfo::PID),
                    started: long(kinfo::STARTED) * 1_000_000
                        + int(kinfo::STARTED + 8).max(0) as u64,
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
        let grown = (table.len() * 3 / 2).max(1024 * kinfo::SIZE);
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

fn parent(pid: i32) -> Option<i32> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer and its size match.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: zeroed is valid for it, and the kernel filled all of it.
    (n == size).then(|| unsafe { info.assume_init() }.pbi_ppid as i32)
}

/// Folders where reading a file can make macOS ask for permission.
fn guarded(path: &Path) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    path.starts_with("/Volumes")
        || home.is_some_and(|home| {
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
        read_processes(&mut self.table.lock())
    }

    fn identify(&self, process: &Process) -> Identity {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let age = now.saturating_sub(Duration::from_micros(process.started));
        let pid = process.pid;
        let path = executable(pid);
        let mut settled = true;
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
                    false => bundle_id(folder),
                };
                Some(Bundle {
                    id,
                    name: folder.file_stem()?.to_string_lossy().into_owned(),
                    app,
                })
            })
            .collect();
        // An app that is a script runs as its shell, and a guarded one can't
        // be read. macOS says which app they are, a moment after they start;
        // what never says so is no app, unless it is in an app's bundle.
        let nameless = bundles.first().is_some_and(|bundle| bundle.id.is_none());
        if nameless || (bundles.is_empty() && parent(pid) == Some(1)) {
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
                None => settled = !nameless && age > OPENING,
            }
        }
        Identity {
            bundles,
            responsible: crate::tap::responsible(pid),
            age,
            settled,
        }
    }

    fn window_owners(&self) -> Result<HashSet<i32>> {
        owners(&mut self.windows.lock(), window_ids, owners_of)
    }

    fn now(&self) -> Duration {
        self.began.elapsed()
    }
}

/// Who owns the windows `list` gives. `known` remembers whom `ask` named.
pub(crate) fn owners(
    known: &mut HashMap<u32, i32>,
    list: impl Fn() -> Result<HashSet<u32>>,
    ask: impl Fn(&[u32]) -> HashMap<u32, i32>,
) -> Result<HashSet<i32>> {
    let mut ids = list()?;
    let mut new: Vec<u32> = ids.iter().copied().collect();
    new.retain(|id| !known.contains_key(id));
    if !new.is_empty() {
        known.extend(ask(&new));
        new.retain(|id| !known.contains_key(id));
    }
    if !new.is_empty() {
        // Gone before it could be asked about, and it may have been in the
        // picture. One that is still there is asked about at the next look.
        ids = list()?;
        if new.iter().any(|id| !ids.contains(id)) {
            bail!("a window closed before it could be checked");
        }
    }
    if known.len() > ids.len() {
        known.retain(|id, _| ids.contains(id));
    }
    Ok(ids.iter().filter_map(|id| known.get(id)).copied().collect())
}

/// Every window's id, on screen or not. The array holds bare numbers.
fn window_ids() -> Result<HashSet<u32>> {
    let list = CGWindowListCreate(CGWindowListOption::OptionAll, 0)
        .context("the open windows can't be listed")?;
    let ids = (0..list.count())
        // SAFETY: the index is within the array, whose values are window ids
        // and not pointers.
        .map(|at| unsafe { list.value_at_index(at) } as usize as u32)
        .collect();
    Ok(ids)
}

fn owners_of(ids: &[u32]) -> HashMap<u32, i32> {
    let values: Vec<*const c_void> = ids.iter().map(|id| *id as usize as *const c_void).collect();
    // SAFETY: without callbacks the array only keeps the numbers.
    let array = unsafe {
        CFArray::new(
            None,
            values.as_ptr().cast_mut(),
            values.len() as isize,
            std::ptr::null(),
        )
    };
    // SAFETY: the array holds window ids, as this function takes them.
    let found = unsafe { CGWindowListCreateDescriptionFromArray(array.as_deref()) };
    let Some(found) = found else {
        return HashMap::new();
    };
    // SAFETY: it holds dictionaries with string keys, and the values of the
    // two keys read here are numbers.
    let found: CFRetained<CFArray<CFDictionary<CFString, CFNumber>>> =
        unsafe { CFRetained::cast_unchecked(found) };
    found
        .iter()
        .filter_map(|window| {
            // SAFETY: exported constants.
            let (id, owner) =
                unsafe { (window.get(kCGWindowNumber), window.get(kCGWindowOwnerPID)) };
            Some((id?.as_i64()? as u32, owner?.as_i64()? as i32))
        })
        .collect()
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
    let id = bundle_id(path).filter(|id| HiddenApp::is_id(id))?;
    let name = path.file_stem()?.to_string_lossy().into_owned();
    Some(HiddenApp { id, name })
}

/// The app `query` names: a bundle id, a running or installed app's name, or
/// the path of its `.app`.
pub(crate) fn find_app(query: &str) -> Result<HiddenApp> {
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
    folders.extend(std::env::var_os("HOME").map(|home| Path::new(&home).join("Applications")));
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
