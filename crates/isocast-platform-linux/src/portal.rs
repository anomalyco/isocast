//! A single user-selected portal stream per display or window source. The
//! portal owns consent and cursor compositing; discovery never opens a
//! share dialog.
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use ashpd::desktop::{
    PersistMode,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use ashpd::enumflags2::BitFlags;
use futures_util::StreamExt;
use isocast_engine::{CaptureFormat, NotChosen, PickedScreen, ScreenTarget, VideoSink};
use isocast_protocol::devices::Display;
use serde::{Deserialize, Serialize};

use crate::{frames::Frame, pipewire_video, x11, x11_session::x11_session};

static SETTINGS_LOCK: Mutex<()> = Mutex::new(());
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static NEXT_SAVED: AtomicU64 = AtomicU64::new(0);
/// Held while a source start or a pick talks to the portal, so at most one
/// sharing dialog is open at a time: the dialog doesn't say which source
/// it is for, and the person answers them one after another.
static DIALOG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const MAX_SETTINGS: u64 = 64 * 1024;
/// The most choices kept: with keys at their longest, they fit in
/// `MAX_SETTINGS`.
const MAX_SAVED: usize = 128;

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    token: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    generation: u64,
    // X11 picks are live-only. Keep any portal grant for a portal session,
    // but never use that unrelated grant to reopen this choice on X11.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    x11: bool,
    width: u32,
    height: u32,
}

impl Saved {
    /// Whether this saved choice can reopen silently with its portal restore
    /// token in the current session. X11 picks are live-only, but keep any
    /// earlier portal grant for a portal session.
    fn remembered(&self, x11: bool) -> bool {
        self.token.is_some() && !(self.x11 && x11)
    }
}

/// Identifies one saved portal grant so an older share closing cannot erase a
/// newer pick's restore token under the same key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Grant {
    generation: u64,
    token: Option<String>,
}

fn settings() -> std::path::PathBuf {
    isocast_protocol::api::setup_path().with_extension("linux-capture.json")
}

fn load(path: &Path) -> Result<BTreeMap<String, Saved>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= MAX_SETTINGS,
        "Linux capture settings exceed 64 KiB"
    );
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_SETTINGS as usize,
        "Linux capture settings exceed 64 KiB"
    );
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid Linux capture settings: {}", path.display()))
}

fn save(key: &str, saved: Saved) -> Result<Grant> {
    save_at(&settings(), key, saved)
}

fn save_at(path: &Path, key: &str, mut saved: Saved) -> Result<Grant> {
    let _lock = SETTINGS_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
    let mut all = load(path)?;
    check_room(&all, key)?;
    let old = all.remove(key);
    let prev_gen = old.as_ref().map_or(0, |entry| entry.generation);
    if saved.x11 {
        saved.token = old.and_then(|entry| entry.token);
    }
    let generation = prev_gen
        .max(NEXT_SAVED.load(Ordering::Relaxed))
        .wrapping_add(1)
        .max(1);
    NEXT_SAVED.store(generation, Ordering::Relaxed);
    saved.generation = generation;
    let grant = Grant {
        generation,
        token: saved.token.clone(),
    };
    all.insert(key.to_owned(), saved);
    write(path, &all)?;
    Ok(grant)
}

/// Refuse a new choice once `MAX_SAVED` are kept.
fn check_room(all: &BTreeMap<String, Saved>, key: &str) -> Result<()> {
    ensure!(
        all.contains_key(key) || all.len() < MAX_SAVED,
        "Linux keeps at most {MAX_SAVED} screen and window choices, and has that many; remove \
         screen or window sources you no longer use, in any scene collection"
    );
    Ok(())
}

fn keep_window_key(key: &str, sources: &std::collections::BTreeSet<String>) -> bool {
    key.strip_prefix(WINDOW_KEY)
        .is_none_or(|source| sources.contains(source))
}

/// Forget the windows chosen for window sources not in `sources`, including
/// any live share still waiting in `HANDOFF`. Display keys stay untouched
/// because `sources` contains only window source ids.
pub fn keep_windows(sources: &std::collections::BTreeSet<String>) -> Result<()> {
    keep_windows_at(&settings(), sources)
}

fn keep_windows_at(path: &Path, sources: &std::collections::BTreeSet<String>) -> Result<()> {
    let removed: Vec<_> = {
        let mut shares = handoff();
        let keys: Vec<String> = shares
            .keys()
            .filter(|key| !keep_window_key(key, sources))
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| shares.remove(&k)).collect()
    };
    // Drop removed shares outside both locks: Share::drop waits for close.
    drop(removed);
    VIDEO_FAILURE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|key, _| keep_window_key(key, sources));
    let _lock = SETTINGS_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
    let mut all = load(path)?;
    let before = all.len();
    all.retain(|key, _| keep_window_key(key, sources));
    if all.len() != before {
        write(path, &all)?;
    }
    Ok(())
}

/// Forget the choice saved under `key` only if it still holds `expected`, so
/// a closing older share never erases a newer pick's restore token.
fn forget_if(path: &Path, key: &str, expected: &Grant) -> Result<()> {
    let _lock = SETTINGS_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
    let mut all = load(path)?;
    let matches = all.get(key).is_some_and(|saved| {
        !saved.x11 && saved.generation == expected.generation && saved.token == expected.token
    });
    if matches {
        all.remove(key);
        write(path, &all)?;
    }
    Ok(())
}

fn write(path: &Path, all: &BTreeMap<String, Saved>) -> Result<()> {
    let bytes = serde_json::to_vec(all)?;
    ensure!(
        bytes.len() <= MAX_SETTINGS as usize,
        "Linux capture settings exceed 64 KiB"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .context("create Linux capture settings temporary file")?;
    let result = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

pub fn displays() -> Result<Vec<Display>> {
    let _lock = SETTINGS_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
    let mut saved = load(&settings())?;
    saved.entry("main".into()).or_default();
    Ok(saved
        .into_iter()
        .filter(|(id, _)| !id.starts_with(WINDOW_KEY))
        .map(|(id, info)| Display {
            name: if id == "main" {
                "Choose a screen".into()
            } else {
                format!("Portal screen {id}")
            },
            main: id == "main",
            id,
            built_in: false,
            width: info.width,
            height: info.height,
            refresh_rate: 0.0,
        })
        .collect())
}

/// Called once if the portal closes a share after it started.
type OnClosed = Box<dyn FnOnce() + Send>;

/// Read the ScreenCast capabilities, never create a session or ask for a grant.
pub fn doctor_check() -> isocast_protocol::api::Check {
    use isocast_protocol::api::{Check, CheckStatus};
    let result = std::thread::spawn(|| -> Result<()> {
        pipewire::sys::require_supported().map_err(anyhow::Error::msg)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let portal = screencast(Duration::from_secs(1)).await?;
                ensure!(
                    portal
                        .available_source_types()
                        .await?
                        .contains(SourceType::Monitor),
                    "portal doesn't offer screen sharing"
                );
                Ok(())
            })
            .await
            .context("desktop portal did not respond")?
        })
    })
    .join()
    .unwrap_or_else(|_| Err(anyhow::anyhow!("portal check stopped")));
    if x11_session() {
        let reason = x11::active_reason()
            .map(|r| format!("X11 capture active: {r}"))
            .or_else(|| {
                result.as_ref().err().and_then(|e| {
                    x11rb::connect(None)
                        .ok()
                        .map(|_| format!("X11 fallback available: ScreenCast unavailable ({e:#})"))
                })
            });
        if let Some(detail) = reason {
            return Check {
                name: "ScreenCast portal".into(),
                status: CheckStatus::Ok,
                detail,
                fix: None,
            };
        }
    }
    let fix = result.is_err().then(|| if pipewire::sys::require_supported().is_err() {
        "Install the PipeWire client library for portal screen capture; restart Isocast after your take.".into()
    } else {
        "Install xdg-desktop-portal and your desktop’s screen-sharing backend (e.g. xdg-desktop-portal-gnome or xdg-desktop-portal-kde), then log in to the desktop again.".into()
    });
    Check {
        name: "ScreenCast portal".into(),
        status: if result.is_ok() {
            CheckStatus::Ok
        } else {
            CheckStatus::Warning
        },
        detail: result.err().map_or_else(
            || {
                "ScreenCast portal + PipeWire preferred: the desktop offers screen sharing. Choose with `isocast screen pick`."
                    .into()
            },
            |e| e.to_string(),
        ),
        fix,
    }
}

struct PortalRuntime {
    handle: tokio::runtime::Handle,
    thread_id: ThreadId,
}

/// One shared current-thread Tokio runtime for portal share watchers and
/// handoff expiry timers. Each share still opens its own D-Bus connection so
/// host-app `Register` stays scoped to that share.
fn portal_runtime() -> Result<&'static PortalRuntime> {
    static RUNTIME: OnceLock<Result<PortalRuntime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let handle = rt.handle().clone();
            let thread = std::thread::Builder::new()
                .name("linux-portal".into())
                .spawn(move || rt.block_on(std::future::pending::<()>()))
                .map_err(|error| error.to_string())?;
            Ok(PortalRuntime {
                handle,
                thread_id: thread.thread().id(),
            })
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("portal runtime: {error}"))
}

/// A screen or window choice that is live right now: waiting in `HANDOFF`
/// for its source, or backing a running capture. Portals without persistent
/// grants and X11 picks keep no restore token, but can start while the live
/// share exists.
struct LiveChoice {
    key: String,
    cursor: bool,
    x11: bool,
    width: u32,
    height: u32,
    closed: Option<Arc<AtomicBool>>,
}

static LIVE: Mutex<Vec<Arc<LiveChoice>>> = Mutex::new(Vec::new());

/// Keeps a live share counted until it drops, whether it is waiting in
/// `HANDOFF` or inside a running capture.
pub(super) struct LiveGuard(Arc<LiveChoice>);

impl LiveGuard {
    fn new(
        key: String,
        cursor: bool,
        x11: bool,
        width: u32,
        height: u32,
        closed: Option<Arc<AtomicBool>>,
    ) -> Self {
        let choice = Arc::new(LiveChoice {
            key,
            cursor,
            x11,
            width,
            height,
            closed,
        });
        LIVE.lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(choice.clone());
        Self(choice)
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        LIVE.lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|choice| !Arc::ptr_eq(choice, &self.0));
    }
}

/// How a screen or window source can start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenChoice {
    /// A live share (a `screen_pick` handoff or a running capture) can be
    /// used without another dialog.
    Live { width: u32, height: u32 },
    /// A saved portal restore token can reopen the last choice.
    Remembered { width: u32, height: u32 },
    /// Nothing is chosen: the source waits for `screen_pick`.
    NeedsPick(&'static str),
}

/// One open portal share: its PipeWire remote and what was chosen, and
/// the task on [`portal_runtime`] that keeps its session open until the
/// share is dropped or the portal closes it.
struct Share {
    /// Taken by the capture that starts PipeWire on it.
    remote: Option<OwnedFd>,
    selected: Selected,
    /// Whether it shows the cursor (a pick hands a share only to a start
    /// that asks the same).
    cursor: bool,
    on_closed: Arc<Mutex<Option<OnClosed>>>,
    /// The portal closed it.
    closed: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    done: Option<mpsc::Receiver<()>>,
    runtime_thread: Option<ThreadId>,
    _live: LiveGuard,
}

impl Drop for Share {
    fn drop(&mut self) {
        // Closing our own session is our shutdown, not a revoked grant.
        self.stopping.store(true, Ordering::Release);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // Handoff expiry drops unclaimed shares on the portal runtime thread;
        // never block that thread waiting on its own task.
        if let Some(done) = self.done.take()
            && self.runtime_thread != Some(std::thread::current().id())
        {
            let _ = done.recv_timeout(Duration::from_secs(3));
        }
    }
}

/// A running screen or window capture. Its fields drop in order: PipeWire
/// stops before the portal session closes.
pub struct Capture {
    video: pipewire_video::Capture,
    share: Share,
}

impl Capture {
    pub fn request_frame(&self) {
        self.video.request_frame();
    }

    pub fn note(&self) -> Option<String> {
        self.video.note()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Disconnecting PipeWire can itself make the compositor close the
        // session. That is our shutdown, not a revoked grant.
        self.share.stopping.store(true, Ordering::Release);
    }
}

/// Shares `screen_pick` opened, each kept a few seconds (with a number
/// telling them apart) for its source to take over when it reopens, so the
/// person chooses once even where the desktop keeps no restore token.
enum Choice {
    Portal(Share),
    X11(x11::Share),
}
impl Choice {
    fn cursor(&self) -> bool {
        match self {
            Self::Portal(s) => s.cursor,
            Self::X11(s) => s.cursor,
        }
    }
}
struct Expiry(tokio::task::AbortHandle);

impl Drop for Expiry {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type HandoffEntry = (u64, Choice, Option<Expiry>);
static HANDOFF: Mutex<BTreeMap<String, HandoffEntry>> = Mutex::new(BTreeMap::new());
const HANDOFF_FOR: Duration = Duration::from_secs(15);
static NEXT_HANDOFF: AtomicU64 = AtomicU64::new(0);

fn handoff() -> std::sync::MutexGuard<'static, BTreeMap<String, HandoffEntry>> {
    HANDOFF.lock().unwrap_or_else(|error| error.into_inner())
}

/// Saved window selections are kept under `window:` and the source's id,
/// apart from displays, so each window source keeps its own window.
const WINDOW_KEY: &str = "window:";
/// The longest key a selection is saved under.
const MAX_KEY: usize = 128;

/// What a target asks the portal to share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Screen,
    Window,
}

impl Kind {
    fn source_type(self) -> SourceType {
        match self {
            Kind::Screen => SourceType::Monitor,
            Kind::Window => SourceType::Window,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Kind::Screen => "screen",
            Kind::Window => "window",
        }
    }
}

/// The key a target's portal selection is saved under, and what it shares.
fn target_key(target: &ScreenTarget<'_>) -> Result<(String, Kind)> {
    match *target {
        ScreenTarget::Display { display: id, .. }
            if !id.is_empty() && !id.starts_with(WINDOW_KEY) =>
        {
            ensure!(
                id.len() <= MAX_KEY,
                "display: a display id must be at most {MAX_KEY} bytes; got {}",
                id.len()
            );
            Ok((id.to_owned(), Kind::Screen))
        }
        ScreenTarget::Window { source, .. } if !source.is_empty() => {
            let key = format!("{WINDOW_KEY}{source}");
            ensure!(
                key.len() <= MAX_KEY,
                "source {source:?}: Linux saves a window source's choice under its id, which \
                 must be at most {} bytes",
                MAX_KEY - WINDOW_KEY.len()
            );
            Ok((key, Kind::Window))
        }
        ScreenTarget::Application { .. } => bail!(
            "application source: Linux's desktop portal shares one screen or one window, never \
             every window of an app; use a window source or a display source instead"
        ),
        _ => bail!(
            "screen target: Linux shares one screen or one window chosen in the desktop portal; \
             give a display source's `display`, or use a window source"
        ),
    }
}

/// Refuse a portal that can't share what the source asks for, instead of
/// showing a dialog with nothing right to choose.
fn check_offered(kind: Kind, offered: BitFlags<SourceType>) -> Result<()> {
    let (wanted, other) = match kind {
        Kind::Screen => ("screens", "a window source"),
        Kind::Window => ("single windows", "a display source"),
    };
    ensure!(
        offered.contains(kind.source_type()),
        "this desktop's screen-sharing portal can't share {wanted} (it offers {offered:?}); use \
         {other} instead"
    );
    Ok(())
}

/// How the dialog was opened: by a source starting, or by `screen_pick`.
#[derive(Clone, Copy)]
enum Asked {
    Start,
    Pick,
}

/// Refuse a stream of the wrong kind. Some desktops' dialogs offer every
/// kind whatever the source asks for (xdg-desktop-portal-hyprland ignores
/// the requested types and shows every kind), so the error tells the person
/// to choose a screen or window again. Keep the wording generic: picker
/// layouts and tab names vary by desktop and portal version. A portal that
/// doesn't say what it shared is trusted.
fn check_shared(kind: Kind, shared: Option<SourceType>, asked: Asked) -> Result<()> {
    let again = match asked {
        Asked::Start => "start the source again and choose",
        Asked::Pick => "choose again and pick",
    };
    match (kind, shared) {
        (_, None) | (Kind::Window, Some(SourceType::Window)) => Ok(()),
        (Kind::Screen, Some(SourceType::Monitor | SourceType::Virtual)) => Ok(()),
        (Kind::Window, Some(shared)) => bail!(
            "window source: a {} was chosen in the desktop's sharing dialog, not a window; \
             {again} a window, or use a display source to record a screen",
            if shared == SourceType::Virtual {
                "region or virtual screen"
            } else {
                "screen"
            }
        ),
        (Kind::Screen, Some(_)) => bail!(
            "display source: a window was chosen in the desktop's sharing dialog, not a screen; \
             {again} a screen, or use a window source to record one window"
        ),
    }
}

/// Whether `target` has a live share or a remembered portal grant it can
/// start from, or still needs `screen_pick`.
pub fn selection(target: &ScreenTarget<'_>, cursor: bool) -> Result<ScreenChoice> {
    selection_at(&settings(), target, cursor, x11_session())
}

fn selection_at(
    path: &Path,
    target: &ScreenTarget<'_>,
    cursor: bool,
    x11: bool,
) -> Result<ScreenChoice> {
    let (key, kind) = target_key(target)?;
    let live = {
        let choices = LIVE.lock().unwrap_or_else(|error| error.into_inner());
        choices.iter().find_map(|choice| {
            (choice.key == key
                && choice.cursor == cursor
                && (!choice.x11 || x11)
                && choice
                    .closed
                    .as_ref()
                    .is_none_or(|closed| !closed.load(Ordering::Acquire)))
            .then_some((choice.width, choice.height))
        })
    };
    if let Some((width, height)) = live {
        return Ok(ScreenChoice::Live { width, height });
    }
    let saved = {
        let _lock = SETTINGS_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
        load(path)?.remove(&key)
    };
    if let Some(saved) = saved
        && saved.remembered(x11)
    {
        return Ok(ScreenChoice::Remembered {
            width: saved.width,
            height: saved.height,
        });
    }
    Ok(ScreenChoice::NeedsPick(kind.noun()))
}

type Session = ashpd::desktop::Session<Screencast>;

async fn screencast(register_timeout: Duration) -> Result<Screencast> {
    // Registration is per D-Bus unique name. Doctor and every new share
    // use their own connection, even in the same process.
    const APP_ID: &str = "dev.isocast.Isocast";
    static FALLBACK_LOG: std::sync::Once = std::sync::Once::new();
    let connection = zbus::Connection::session().await?;
    if ashpd::is_sandboxed() {
        FALLBACK_LOG.call_once(
            || isocast_diagnostics::diagnostic!("info"; "using the sandbox-provided portal app ID"),
        );
    } else {
        let register =
            ashpd::register_host_app_with_connection(connection.clone(), APP_ID.try_into()?);
        if let Err(error) = tokio::time::timeout(register_timeout, register)
            .await
            .context("Registry timed out")
            .and_then(|result| Ok(result?))
        {
            FALLBACK_LOG.call_once(|| isocast_diagnostics::diagnostic!("info"; "portal app ID registration unavailable ({error}); continuing without registration"));
        }
    }
    Screencast::with_connection(connection)
        .await
        .context("connect to desktop ScreenCast portal")
}

/// The ScreenCast portal on a connection of its own, and a new session.
async fn connect() -> Result<(Screencast, Session)> {
    // A dedicated connection belongs to the caller's runtime. ASHPD's
    // process-global connection would outlive the first runtime.
    tokio::time::timeout(Duration::from_secs(10), async {
        let portal = screencast(Duration::from_secs(5)).await?;
        let session = portal.create_session(Default::default()).await?;
        Ok::<_, anyhow::Error>((portal, session))
    })
    .await
    .context("desktop portal connection timed out")?
}

/// The one stream the portal started for a selection.
struct Selected {
    node: u32,
    width: u32,
    height: u32,
    /// The portal gave a restore token: later starts reopen it silently.
    remembered: bool,
    grant: Grant,
}

/// Ask the portal for one screen or window of `kind`, which `token` may
/// grant without its dialog. A stream of the right kind is saved under
/// `key`; one of the wrong kind is refused and the grant under `key`
/// cleared, so the next start asks again.
async fn select(
    portal: &Screencast,
    session: &Session,
    key: &str,
    kind: Kind,
    asked: Asked,
    cursor: Option<CursorMode>,
    prior: Option<&Grant>,
) -> Result<Selected> {
    check_offered(kind, portal.available_source_types().await?)
        .context(BackendUnavailable("unsupported source kind"))?;
    let options = SelectSourcesOptions::default()
        .set_sources(Some(kind.source_type().into()))
        .set_multiple(false)
        .set_cursor_mode(cursor)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(prior.and_then(|grant| grant.token.as_deref()));
    portal.select_sources(session, options).await?.response()?;
    let response = portal
        .start(session, None, Default::default())
        .await?
        .response()?;
    ensure!(
        response.streams().len() == 1,
        "desktop portal must return exactly one screen per source"
    );
    let stream = &response.streams()[0];
    if let Err(error) = check_shared(kind, stream.source_type(), asked) {
        // A start spent the saved token on the wrong kind; forget it so the
        // source waits for a pick. A pick used no token, so the earlier
        // choice stays.
        if let (Asked::Start, Some(prior)) = (asked, prior) {
            let _ = forget_if(&settings(), key, prior);
        }
        return Err(error);
    }
    let (width, height) = stream.size().unwrap_or((0, 0));
    let (width, height) = (width.max(0) as u32, height.max(0) as u32);
    let token = response.restore_token().map(str::to_owned);
    let remembered = token.is_some();
    let grant = save(
        key,
        Saved {
            token,
            generation: 0,
            x11: false,
            width,
            height,
        },
    )?;
    Ok(Selected {
        node: stream.pipe_wire_node_id(),
        width,
        height,
        remembered,
        grant,
    })
}

/// A restore token is single-use. Read it only after any earlier dialog
/// has finished spending it and saving its replacement.
async fn begin_dialog(
    path: &Path,
    key: &str,
    kind: Kind,
    asked: Asked,
    wait: Duration,
) -> Result<(tokio::sync::MutexGuard<'static, ()>, Option<Grant>)> {
    let guard = tokio::time::timeout(wait, DIALOG.lock())
        .await
        .context("another source's sharing dialog is open; answer it first")?;
    let _lock = SETTINGS_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("capture settings lock poisoned"))?;
    let mut all = load(path)?;
    let grant = match asked {
        Asked::Start => {
            let saved = all
                .remove(key)
                .filter(|saved| saved.remembered(x11_session()))
                .ok_or(NotChosen { what: kind.noun() })?;
            Some(Grant {
                generation: saved.generation,
                token: saved.token,
            })
        }
        Asked::Pick => {
            check_room(&all, key)?;
            None
        }
    };
    Ok((guard, grant))
}

/// Open a portal share for `key`. A start restores its token where the
/// portal can, else the portal shows its sharing dialog; a pick always
/// shows it. Waiting for an earlier dialog and answering this one share one
/// budget (up to 75 s queued / 70 s answer within 95 s for a start, 180 s
/// within 205 s for a pick) so sources can be answered one after another.
fn open(key: String, kind: Kind, asked: Asked, cursor: bool) -> Result<Share> {
    // Before asking the desktop for consent. An explicit X11 pick can still
    // fall back without PipeWire, and a picked native X11 stream bypasses open.
    pipewire::sys::require_supported().map_err(BackendUnavailable)?;
    let (answer, dialog_wait) = match asked {
        Asked::Start => (Duration::from_secs(70), Duration::from_secs(75)),
        Asked::Pick => (Duration::from_secs(180), Duration::from_secs(180)),
    };
    // Leaves >= 20 s after dialog_wait for 10 s connect + 5 s subscription +
    // opening, and 5 s spare before recv_timeout (100 s for Start; + 15 s
    // PipeWire fits the 120 s open budget).
    let open_budget = answer + Duration::from_secs(25);
    let runtime = portal_runtime()?;
    let on_closed: Arc<Mutex<Option<OnClosed>>> = Arc::default();
    let closed = Arc::new(AtomicBool::new(false));
    let stopping = Arc::new(AtomicBool::new(false));
    let (thread_closed, thread_on_closed, thread_stopping) =
        (closed.clone(), on_closed.clone(), stopping.clone());
    let (send, receive) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    let live_key = key.clone();
    let task = runtime.handle.spawn(async move {
        let _done = done_tx;
        let result: Result<()> = async {
            let deadline = Instant::now() + open_budget;
            let path = settings();
            let (dialog, prior) = tokio::select! {
                _ = &mut stopped => return Ok(()),
                result = begin_dialog(&path, &key, kind, asked, dialog_wait) => result?,
            };
            let (portal, session) = tokio::select! {
                _ = &mut stopped => return Ok(()),
                result = connect() => result.context(BackendUnavailable("ScreenCast connection failed"))?,
            };
            let mut closed = tokio::time::timeout(Duration::from_secs(5), session.receive_closed())
                .await
                .context("desktop portal signal subscription timed out")??;
            let answer_wait = deadline
                .saturating_duration_since(Instant::now())
                .min(answer);
            let opening = async {
                let available = portal.available_cursor_modes().await?;
                let requested = if cursor {
                    CursorMode::Embedded
                } else {
                    CursorMode::Hidden
                };
                if !available.contains(requested) {
                    bail!(BackendUnavailable(
                        "desktop portal cannot provide the requested cursor mode"
                    ));
                }
                let selected = select(
                    &portal,
                    &session,
                    &key,
                    kind,
                    asked,
                    Some(requested),
                    prior.as_ref(),
                )
                .await?;
                let fd = portal
                    .open_pipe_wire_remote(&session, Default::default())
                    .await
                    .context(BackendUnavailable("portal PipeWire connection failed"))?;
                Ok::<_, anyhow::Error>((fd, selected))
            };
            let opened = tokio::select! {
                _ = &mut stopped => Err(anyhow::anyhow!("screen sharing cancelled")),
                result = tokio::time::timeout(answer_wait, opening) => result
                    .with_context(|| format!(
                        "nothing was chosen in the desktop's sharing dialog within {} s",
                        answer_wait.as_secs().max(1)
                    ))
                    .and_then(|result| result),
            };
            // The portal couldn't restore a start's saved choice, and its
            // dialog was cancelled or left: forget the spent token, so the
            // source waits for a pick instead of showing the dialog again.
            // A pick used no token, so the earlier choice stays.
            if let (Asked::Start, Some(prior), Err(error)) = (asked, &prior, &opened)
                && (error.is::<tokio::time::error::Elapsed>()
                    || error.chain().any(|cause| {
                        matches!(
                            cause.downcast_ref::<ashpd::Error>(),
                            Some(ashpd::Error::Response(_))
                        )
                    }))
            {
                let _ = forget_if(&path, &key, prior);
            }
            drop(dialog);
            let saved_grant = opened.as_ref().ok().map(|(_, s)| s.grant.clone());
            if send.try_send(opened).is_ok()
                && let Some(grant) = saved_grant
            {
                tokio::select! {
                    biased;
                    _ = stopped => {},
                    event = closed.next() => {
                        if !thread_stopping.load(Ordering::Acquire) {
                            if event.is_some() {
                                end_share(&path, &key, &thread_closed, &grant);
                            } else {
                                // D-Bus disconnect is not a Session::Closed
                                // revocation: stop capture, keep the token.
                                thread_closed.store(true, Ordering::Release);
                            }
                            let on_closed = thread_on_closed
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take();
                            if let Some(on_closed) = on_closed {
                                on_closed();
                            }
                        }
                    },
                }
            }
            drop(closed);
            let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let _ = send.try_send(Err(error));
        }
    });
    let (remote, selected) = match receive.recv_timeout(answer + Duration::from_secs(30)) {
        Ok(Ok(opened)) => opened,
        result => {
            stopping.store(true, Ordering::Release);
            let _ = stop.send(());
            if matches!(
                done_rx.recv_timeout(Duration::from_secs(3)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                task.abort();
            }
            return Err(match result {
                Ok(Err(error)) => error,
                _ => anyhow::anyhow!("desktop portal did not respond"),
            });
        }
    };
    let live = LiveGuard::new(
        live_key,
        cursor,
        false,
        selected.width,
        selected.height,
        Some(closed.clone()),
    );
    Ok(Share {
        remote: Some(remote),
        selected,
        cursor,
        on_closed,
        closed,
        stopping,
        stop: Some(stop),
        done: Some(done_rx),
        runtime_thread: Some(runtime.thread_id),
        _live: live,
    })
}

#[derive(Debug)]
struct BackendUnavailable(&'static str);
impl std::fmt::Display for BackendUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for BackendUnavailable {}

fn backend_failure(e: &anyhow::Error) -> bool {
    use ashpd::{Error, PortalError, desktop::ResponseError};
    // Only a technical failure can offer a different picker. A timeout
    // answering, explicit denial, cancel, wrong selection or busy dialog isn't one.
    let bus_denied = |e: &zbus::Error| match e {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.AccessDenied"
                | "org.freedesktop.DBus.Error.AuthFailed"
                | "org.freedesktop.portal.Error.NotAllowed"
                | "org.freedesktop.portal.Error.Cancelled"
        ),
        zbus::Error::FDO(e) => matches!(
            **e,
            zbus::fdo::Error::AccessDenied(_) | zbus::fdo::Error::AuthFailed(_)
        ),
        _ => false,
    };
    if e.downcast_ref::<zbus::Error>().is_some_and(bus_denied) {
        return false;
    }
    match e.downcast_ref::<Error>() {
        Some(Error::Zbus(e) | Error::Portal(PortalError::ZBus(e))) if bus_denied(e) => false,
        Some(
            Error::Response(ResponseError::Cancelled)
            | Error::Portal(PortalError::NotAllowed(_) | PortalError::Cancelled(_)),
        ) => false,
        Some(
            Error::PortalNotFound(_)
            | Error::RequiresVersion(..)
            | Error::Response(ResponseError::Other)
            | Error::Portal(PortalError::Failed(_)),
        ) => true,
        _ => e.is::<BackendUnavailable>(),
    }
}

// A portal may open its dialog successfully but supply no usable PipeWire
// frames. Offer X11 on the next *explicit* pick only; never start it silently.
static VIDEO_FAILURE: Mutex<BTreeMap<String, (std::time::Instant, String)>> =
    Mutex::new(BTreeMap::new());

pub fn pick(target: &ScreenTarget<'_>, cursor: bool) -> Result<PickedScreen> {
    let (key, kind) = target_key(target)?;
    let failure = VIDEO_FAILURE
        .lock()
        .unwrap()
        .remove(&key)
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(120) && x11_session())
        .map(|(_, why)| why);
    let (share, picked) = match failure.map_or_else(
        || open(key.clone(), kind, Asked::Pick, cursor).map_err(|e| (backend_failure(&e), e)),
        |why| Err((true, anyhow::anyhow!(why))),
    ) {
        Ok(share) => {
            // The size it records at: even, or 0 if the portal didn't say.
            let even = |size: u32| {
                if size == 0 {
                    0
                } else {
                    pipewire_video::even(size)
                }
            };
            let picked = PickedScreen {
                width: even(share.selected.width),
                height: even(share.selected.height),
                remembered: share.selected.remembered,
            };
            (Choice::Portal(share), picked)
        }
        Err((true, e)) if x11_session() => {
            let _dialog = DIALOG
                .try_lock()
                .context("another sharing dialog is open")?;
            let why = format!("{e:#}");
            let mut share = x11::Share::pick(kind == Kind::Window, cursor, why.clone())
                .with_context(|| format!("ScreenCast unavailable ({why}); X11 picker"))?;
            let (width, height) = share.size();
            save(
                &key,
                Saved {
                    token: None,
                    generation: 0,
                    x11: true,
                    width,
                    height,
                },
            )?;
            share.track(LiveGuard::new(
                key.clone(),
                cursor,
                true,
                width,
                height,
                None,
            ));
            (
                Choice::X11(share),
                PickedScreen {
                    width,
                    height,
                    remembered: false,
                },
            )
        }
        Err((_, e)) => return Err(e.context("screen_pick")),
    };
    let number = NEXT_HANDOFF.fetch_add(1, Ordering::Relaxed);
    // The expiry starts first: a share is never kept without one.
    let runtime = portal_runtime()?;
    let expiring = key.clone();
    let expiry = runtime
        .handle
        .spawn(async move {
            tokio::time::sleep(HANDOFF_FOR).await;
            let mut shares = handoff();
            let expired = match shares.get(&expiring) {
                Some((kept, _, _)) if *kept == number => shares.remove(&expiring),
                _ => None,
            };
            // Drop the share after unlocking; Share::drop avoids blocking when
            // running on the portal runtime thread.
            drop(shares);
            drop(expired);
        })
        .abort_handle();
    let replaced = handoff().insert(key, (number, share, Some(Expiry(expiry))));
    drop(replaced);
    Ok(picked)
}

pub fn capture(
    target: ScreenTarget<'_>,
    fps: u32,
    ten_bit: bool,
    cursor: bool,
    sink: VideoSink<Frame>,
) -> Result<(crate::platform::Capture, CaptureFormat)> {
    ensure!(
        !ten_bit,
        "Linux screen capture: 10-bit capture is not supported; select 8-bit ISO recording"
    );
    let (key, kind) = target_key(&target)?;
    // A share picked for this key, if it shows the cursor as this source
    // does; another source on the same display may take one that doesn't.
    let picked = {
        let mut shares = handoff();
        match shares.get(&key) {
            Some((_, share, _)) if share.cursor() == cursor => shares.remove(&key),
            _ => None,
        }
    };
    let mut share = match picked {
        Some((_, Choice::X11(share), _)) if x11_session() => {
            let (capture, format) = x11::start(share, fps, sink)?;
            return Ok((crate::platform::Capture::X11(capture), format));
        }
        Some((_, Choice::Portal(share), _)) => share,
        _ => open(key.clone(), kind, Asked::Start, cursor)?,
    };
    let on_stopped: Arc<dyn Fn(String) + Send + Sync> = Arc::from(sink.stopped);
    let portal_stopped = on_stopped.clone();
    let reason = closed_reason(&target);
    *share
        .on_closed
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        Some(Box::new(move || portal_stopped(reason)));
    ensure!(
        !share.closed.load(Ordering::Acquire),
        "{}",
        closed_reason(&target)
    );
    let remote = share
        .remote
        .take()
        .context("desktop portal share has no remote")?;
    let closed = share.closed.clone();
    let grant = share.selected.grant.clone();
    let reason = closed_reason(&target);
    let picked_key = key.clone();
    let (video, format) = pipewire_video::start(
        remote,
        share.selected.node,
        fps,
        move || {
            end_share(&settings(), &key, &closed, &grant);
            reason
        },
        VideoSink {
            frame: sink.frame,
            stopped: Box::new(move |reason| on_stopped(reason)),
        },
    )
    .inspect_err(|error| {
        if x11_session() && !share.closed.load(Ordering::Acquire) {
            let mut failures = VIDEO_FAILURE.lock().unwrap();
            failures.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(120));
            if failures.len() < MAX_SAVED {
                failures.insert(
                    picked_key,
                    (
                        std::time::Instant::now(),
                        format!("portal video failed: {error:#}"),
                    ),
                );
            }
        }
    })?;
    Ok((
        crate::platform::Capture::Screen(Capture { video, share }),
        format,
    ))
}

/// Both `Closed` and node removal can arrive for the same share, and another
/// pick or share may already have replaced the saved entry under `key`.
fn end_share(path: &Path, key: &str, closed: &AtomicBool, grant: &Grant) {
    if !closed.swap(true, Ordering::AcqRel)
        && let Err(error) = forget_if(path, key, grant)
    {
        isocast_diagnostics::diagnostic!("warn"; "could not forget the ended share {key:?}: {error:#}");
    }
}

/// The stop reason when a portal share or its PipeWire node goes away.
fn closed_reason(target: &ScreenTarget<'_>) -> String {
    match *target {
        ScreenTarget::Window { source, .. } => format!(
            "the window shared for source {source:?} was closed, or its sharing was stopped; \
             choose a window with `isocast screen pick {source}` (method `screen_pick`)"
        ),
        ScreenTarget::Display {
            display, source, ..
        } => format!(
            "sharing display {display:?} was stopped; choose a screen with `isocast screen pick {source}` (method `screen_pick`)"
        ),
        _ => "screen sharing was stopped".into(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_declined_or_cancelled_share_is_not_a_backend_failure() {
        for response in [
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled),
            ashpd::Error::Portal(ashpd::PortalError::NotAllowed("denied".into())),
        ] {
            let e = anyhow::Error::new(response)
                .context(BackendUnavailable("ScreenCast connection failed"));
            assert!(!backend_failure(&e));
        }
        assert!(!backend_failure(&anyhow::anyhow!(
            "another sharing dialog is open"
        )));
        assert!(backend_failure(&anyhow::anyhow!(BackendUnavailable(
            "no ScreenCast"
        ))));
    }
    use super::*;

    fn window(source: &str) -> ScreenTarget<'_> {
        ScreenTarget::Window {
            app: "firefox",
            title: None,
            source,
        }
    }

    fn display(id: &str) -> ScreenTarget<'_> {
        ScreenTarget::Display {
            display: id,
            source: "slides",
            hidden: &[],
        }
    }

    #[test]
    fn each_window_source_keeps_its_own_grant_apart_from_displays() {
        assert_eq!(
            target_key(&display("main")).unwrap(),
            ("main".into(), Kind::Screen)
        );
        assert_eq!(
            target_key(&window("slides")).unwrap(),
            ("window:slides".into(), Kind::Window)
        );
        // Two sources of one app, matched by the same app, keep two grants.
        assert_ne!(
            target_key(&window("slides")).unwrap(),
            target_key(&window("notes")).unwrap()
        );
        for refused in [display(""), display("window:slides"), window("")] {
            assert!(target_key(&refused).is_err());
        }
        let longest = "x".repeat(MAX_KEY - WINDOW_KEY.len());
        assert!(target_key(&window(&longest)).is_ok());
        let error = target_key(&window(&format!("{longest}x")))
            .unwrap_err()
            .to_string();
        assert!(error.contains("which must be at most 121 bytes"), "{error}");
        let long = "x".repeat(MAX_KEY + 1);
        let error = target_key(&display(&long)).unwrap_err().to_string();
        assert!(
            error.starts_with("display: a display id must be at most 128 bytes"),
            "{error}"
        );
    }

    #[test]
    fn a_full_store_refuses_new_choices_but_keeps_replacing_old_ones() {
        let mut all: BTreeMap<String, Saved> = (0..MAX_SAVED)
            .map(|n| (format!("{WINDOW_KEY}{n}"), Saved::default()))
            .collect();
        check_room(&all, "window:0").unwrap();
        let error = check_room(&all, "window:new").unwrap_err().to_string();
        assert!(
            error.starts_with("Linux keeps at most 128 screen and window choices"),
            "{error}"
        );
        all.remove("window:0");
        check_room(&all, "window:new").unwrap();
        // At their longest, that many still fit the settings file.
        let longest: BTreeMap<String, Saved> = (0..MAX_SAVED)
            .map(|n| {
                let key = format!("{n:0>width$}", width = MAX_KEY);
                let saved = Saved {
                    token: Some("f".repeat(64)),
                    generation: u64::MAX,
                    x11: true,
                    width: u32::MAX,
                    height: u32::MAX,
                };
                (key, saved)
            })
            .collect();
        assert!(serde_json::to_vec(&longest).unwrap().len() <= MAX_SETTINGS as usize);
    }

    #[test]
    fn a_closed_share_names_the_pick_that_chooses_again() {
        assert_eq!(
            closed_reason(&window("terminal")),
            "the window shared for source \"terminal\" was closed, or its sharing was stopped; \
             choose a window with `isocast screen pick terminal` (method `screen_pick`)"
        );
        assert_eq!(
            closed_reason(&display("main")),
            "sharing display \"main\" was stopped; choose a screen with `isocast screen pick slides` (method `screen_pick`)"
        );
        let not_chosen = NotChosen {
            what: Kind::Window.noun(),
        };
        assert_eq!(not_chosen.to_string(), "no window is chosen for it yet");
    }

    #[test]
    fn application_sources_suggest_a_window_or_display() {
        let error = target_key(&ScreenTarget::Application {
            app: "firefox",
            display: "main",
        })
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("application source:"), "{error}");
        assert!(
            error.contains("use a window source or a display source"),
            "{error}"
        );
    }

    #[test]
    fn selection_tells_live_shares_remembered_grants_and_needs_pick() {
        let path = saved_choices();
        write(&path, &BTreeMap::new()).unwrap();
        let screen = display("main");
        let window = window("terminal");
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        assert_eq!(
            selection_at(&path, &window, false, false).unwrap(),
            ScreenChoice::NeedsPick("window")
        );

        // A saved size without a restore token (an X11 pick or a portal that
        // did not persist) is not a remembered grant.
        save_at(
            &path,
            "main",
            Saved {
                token: None,
                x11: true,
                width: 1920,
                height: 1080,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        assert_eq!(
            selection_at(&path, &screen, true, true).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );

        // A restore token remembers the choice without a live share.
        save_at(
            &path,
            "main",
            Saved {
                token: Some("token".into()),
                width: 1920,
                height: 1080,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::Remembered {
                width: 1920,
                height: 1080,
            }
        );
        assert_eq!(
            selection_at(&path, &screen, true, true).unwrap(),
            ScreenChoice::Remembered {
                width: 1920,
                height: 1080,
            }
        );

        // An X11 saved flag is only usable by a portal session, like
        // Asked::Start.
        save_at(
            &path,
            "main",
            Saved {
                token: Some("token".into()),
                x11: true,
                width: 800,
                height: 600,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            selection_at(&path, &screen, true, true).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::Remembered {
                width: 800,
                height: 600,
            }
        );

        // A live portal share works without any saved grant, for its cursor
        // setting only, and stops counting when closed or dropped.
        write(&path, &BTreeMap::new()).unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let live = LiveGuard::new("main".into(), true, false, 1280, 720, Some(closed.clone()));
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::Live {
                width: 1280,
                height: 720,
            }
        );
        assert_eq!(
            selection_at(&path, &screen, false, false).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        closed.store(true, Ordering::Release);
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        drop(live);

        // A live X11 share only counts in an X11 session.
        let live = LiveGuard::new("main".into(), true, true, 801, 601, None);
        assert_eq!(
            selection_at(&path, &screen, true, false).unwrap(),
            ScreenChoice::NeedsPick("screen")
        );
        assert_eq!(
            selection_at(&path, &screen, true, true).unwrap(),
            ScreenChoice::Live {
                width: 801,
                height: 601,
            }
        );
        drop(live);

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    fn saved_choices() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "isocast-portal-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("choices.json");
        let choices = ["window:terminal", "main"].map(|key| {
            (
                key.to_owned(),
                Saved {
                    token: Some("first".into()),
                    ..Default::default()
                },
            )
        });
        write(&path, &choices.into()).unwrap();
        path
    }

    #[tokio::test]
    async fn an_ended_node_forgets_only_its_share_and_retry_needs_a_pick() {
        let path = saved_choices();
        let (key, kind) = target_key(&window("terminal")).unwrap();
        let closed = AtomicBool::new(false);
        let grant = Grant {
            generation: 0,
            token: Some("first".into()),
        };
        end_share(&path, &key, &closed, &grant);
        let err = begin_dialog(&path, &key, kind, Asked::Start, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref::<NotChosen>().unwrap().what, "window");
        let mut choices = load(&path).unwrap();
        assert!(choices.contains_key("main"));
        // A late Closed for the same share must not forget a fresh pick.
        choices.insert(key.clone(), Saved::default());
        write(&path, &choices).unwrap();
        end_share(&path, &key, &closed, &grant);
        assert!(load(&path).unwrap().contains_key(&key));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn ending_an_older_share_keeps_a_newer_picks_restore_token() {
        let path = saved_choices();
        let grant_a = save_at(
            &path,
            "main",
            Saved {
                token: Some("token-a".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let grant_b = save_at(
            &path,
            "main",
            Saved {
                token: Some("token-b".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(grant_a.generation, grant_b.generation);
        end_share(&path, "main", &AtomicBool::new(false), &grant_a);
        assert_eq!(
            load(&path)
                .unwrap()
                .get("main")
                .and_then(|s| s.token.as_deref()),
            Some("token-b")
        );
        end_share(&path, "main", &AtomicBool::new(false), &grant_b);
        assert!(!load(&path).unwrap().contains_key("main"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn keep_windows_prunes_removed_handoffs_and_preserves_displays() {
        let path = saved_choices();
        save_at(&path, "secondary", Saved::default()).unwrap();
        save_at(&path, "window:kept", Saved::default()).unwrap();
        let dummy = || {
            Choice::Portal(Share {
                remote: None,
                selected: Selected {
                    node: 1,
                    width: 0,
                    height: 0,
                    remembered: false,
                    grant: Grant {
                        generation: 1,
                        token: None,
                    },
                },
                cursor: false,
                on_closed: Arc::default(),
                closed: Arc::new(AtomicBool::new(false)),
                stopping: Arc::new(AtomicBool::new(false)),
                stop: None,
                done: None,
                runtime_thread: None,
                _live: LiveGuard::new("test".into(), false, false, 0, 0, None),
            })
        };
        {
            let mut shares = handoff();
            shares.insert("window:terminal".into(), (1, dummy(), None));
            shares.insert("window:kept".into(), (2, dummy(), None));
            shares.insert("main".into(), (3, dummy(), None));
        }
        let kept = std::collections::BTreeSet::from(["kept".to_owned()]);
        keep_windows_at(&path, &kept).unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.contains_key("window:terminal"));
        assert!(saved.contains_key("window:kept"));
        assert!(saved.contains_key("main"));
        assert!(saved.contains_key("secondary"));
        {
            let mut shares = handoff();
            assert!(!shares.contains_key("window:terminal"));
            assert!(shares.remove("window:kept").is_some());
            assert!(shares.remove("main").is_some());
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn two_starts_on_one_display_use_successive_restore_tokens() {
        let path = saved_choices();
        let start = || {
            begin_dialog(
                &path,
                "main",
                Kind::Screen,
                Asked::Start,
                Duration::from_secs(10),
            )
        };
        let (first, grant) = start().await.unwrap();
        assert_eq!(
            grant.as_ref().and_then(|g| g.token.as_deref()),
            Some("first")
        );
        let mut second = Box::pin(start());
        assert!(futures_util::poll!(&mut second).is_pending());
        let mut choices = load(&path).unwrap();
        choices.get_mut("main").unwrap().token = Some("renewed".into());
        write(&path, &choices).unwrap();
        drop(first);
        let (_second, grant) = second.await.unwrap();
        assert_eq!(
            grant.as_ref().and_then(|g| g.token.as_deref()),
            Some("renewed")
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_portal_that_cannot_share_the_kind_is_refused_before_its_dialog() {
        let monitors = BitFlags::from(SourceType::Monitor);
        check_offered(Kind::Screen, monitors).unwrap();
        let error = check_offered(Kind::Window, monitors)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("this desktop's screen-sharing portal can't share single windows"),
            "{error}"
        );
        assert!(error.ends_with("use a display source instead"), "{error}");
        check_offered(Kind::Window, SourceType::Monitor | SourceType::Window).unwrap();
    }

    #[test]
    fn the_wrong_kind_chosen_in_the_dialog_is_refused() {
        for (kind, shared) in [
            (Kind::Window, Some(SourceType::Window)),
            (Kind::Window, None),
            (Kind::Screen, Some(SourceType::Monitor)),
            (Kind::Screen, Some(SourceType::Virtual)),
            (Kind::Screen, None),
        ] {
            check_shared(kind, shared, Asked::Start).unwrap();
        }
        let refused = |kind, shared, asked| {
            check_shared(kind, Some(shared), asked)
                .unwrap_err()
                .to_string()
        };
        let display = refused(Kind::Screen, SourceType::Window, Asked::Pick);
        assert_eq!(
            display,
            "display source: a window was chosen in the desktop's sharing dialog, not a screen; \
             choose again and pick a screen, or use a window source to record one window"
        );
        let window = refused(Kind::Window, SourceType::Monitor, Asked::Start);
        assert_eq!(
            window,
            "window source: a screen was chosen in the desktop's sharing dialog, not a window; \
             start the source again and choose a window, or use a display source to record a \
             screen"
        );
        let virtual_screen = refused(Kind::Window, SourceType::Virtual, Asked::Pick);
        assert_eq!(
            virtual_screen,
            "window source: a region or virtual screen was chosen in the desktop's sharing \
             dialog, not a window; choose again and pick a window, or use a display source to \
             record a screen"
        );
        // Picker tabs differ between desktops and portal versions (for
        // example xdg-desktop-portal-hyprland has Monitors, not Outputs).
        for message in [&display, &window, &virtual_screen] {
            assert!(!message.contains(" tab"), "{message}");
        }
    }
}
