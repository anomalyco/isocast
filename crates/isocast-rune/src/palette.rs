//! Search: everything the app can do, by typing (⌘K, Ctrl+K off the Mac).
//! Each area lists its own actions, over the functions its buttons use. An
//! action is one intent, never a toggle: Enter either does what the row says
//! or, when that is already so, nothing.
pub mod find;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use isocast_protocol::Setup;
use isocast_protocol::hotkeys::Binding;
use rune::{
    Anim, AutoComplete, Curve, Easing, El, GrowthSpec, HasPopup, Key, KeyEvent, LiveRegion,
    ScrollSpec, Tx, TxHandler, col, el, row,
};
use serde_json::{Value, json};

use crate::desktop::{prefs_path, read_prefs, write_prefs};
use crate::{App, hotkeys, kit, projectors};

/// How many used actions are kept, and where in this computer's preferences.
const RECENT: usize = 8;
const PREFS: &str = "recent_actions";

/// A second Enter or click this soon belongs to the first: it never reaches
/// what the palette was over, or what it opened.
const SETTLE: f64 = 0.4;

const ROW: f32 = 30.;
const TOP: f32 = 64.;
/// The field, and what is around it and the list.
const HEAD: f32 = 62.;
/// What shows of the row after the last whole one, fading out: there is more.
const PEEK: f32 = 21.;
const FADE: f32 = 24.;
const FIELD: &str = "palette:field";
const VIEW: &str = "palette:view";
const LIST: &str = "palette:list";

#[derive(Default)]
pub struct State {
    open: Option<Open>,
    /// Subjects, latest first: "source/mic/mute", whether it was muted or
    /// unmuted.
    recent: Vec<String>,
    settling: Option<Settling>,
    /// The rows on screen, while what they list and the words stay the same.
    rows: RefCell<Option<Rc<[Item]>>>,
    behind: Behind,
}

/// What changed by itself since the window was last drawn. The monitors get a
/// picture sixty times a second, and typing changes only Search: neither is a
/// reason to lay out every scene and source behind it again.
#[derive(Default)]
struct Behind {
    pictures: Cell<bool>,
    other: Cell<bool>,
    monitors: Cell<u64>,
    rest: Cell<u64>,
}

#[derive(Default)]
struct Open {
    query: String,
    /// The chosen row's id. It stays chosen wherever the row goes; when it
    /// goes away nothing is, so Enter can't mean another one.
    chosen: Option<String>,
    /// Chosen with the arrows, so typing on doesn't move it.
    by_hand: bool,
    /// Where the chosen row was last.
    at: usize,
}

struct Settling {
    until: f64,
    clicked: bool,
    /// Enter hasn't been let go since.
    held: bool,
}

impl State {
    /// A poll changed something, or only the monitors' pictures.
    pub fn changed(&self, other: bool) {
        let what = if other {
            &self.behind.other
        } else {
            &self.behind.pictures
        };
        what.set(true);
    }

    /// Before each time the window is drawn.
    pub fn drawing(&self) {
        let behind = &self.behind;
        let more = |count: &Cell<u64>| count.set(count.get().wrapping_add(1));
        let pictures = behind.pictures.replace(false);
        // Any control may have done something, but not one behind Search.
        let other = behind.other.replace(false) || self.open.is_none();
        if other {
            more(&behind.rest);
            self.rows.take();
        }
        if other || pictures {
            more(&behind.monitors);
        }
    }

    pub fn load() -> Self {
        let mut state = Self::default();
        if let Ok(prefs) = read_prefs(&prefs_path()) {
            let used = prefs[PREFS].as_array().into_iter().flatten();
            let used = used.filter_map(Value::as_str).map(str::to_owned);
            state.recent = used.take(RECENT).collect();
        }
        state
    }

    pub fn save(&self) -> std::io::Result<()> {
        let mut prefs = read_prefs(&prefs_path())?;
        if self.recent.is_empty() && prefs[PREFS].is_null() {
            return Ok(());
        }
        prefs[PREFS] = json!(self.recent);
        write_prefs(&prefs_path(), prefs)
    }
}

enum Readiness {
    Ready,
    /// It is already so, in the word that says it: "Muted".
    Already(&'static str),
    /// Its button would be dimmed.
    Off,
}

enum Keys {
    None,
    /// The app's own.
    App(&'static str),
    /// Whatever the profile binds to one of these, with these arguments.
    Bound(&'static [&'static str], Args),
}

type Args = Vec<(&'static str, String)>;

/// Of rows that answer as well, which comes first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// What people do during a show: switch, mute, show, hide, cover.
    Live,
    /// The Properties of the very source that was typed.
    Named,
    Other,
    Properties,
    Setting,
}

/// One thing the app can do now, or could.
pub struct Item {
    /// Its subject, then what happens to it: "source/mic/mute/on".
    id: String,
    name: String,
    place: Cow<'static, str>,
    also: &'static [&'static str],
    readiness: Readiness,
    /// It puts the show on air or ends some of it: it has to be asked for.
    careful: bool,
    /// It is about what runs now, which its own button is there for.
    running: bool,
    /// It changes what viewers see: its name's first word has to be typed.
    verb: bool,
    rank: Rank,
    /// The word of its name where a scene's or source's own name begins.
    own: Option<usize>,
    keys: Keys,
    run: Box<dyn Fn(&mut App)>,
}

impl Item {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        place: impl Into<Cow<'static, str>>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            place: place.into(),
            also: &[],
            readiness: Readiness::Ready,
            careful: false,
            running: false,
            verb: false,
            rank: Rank::Other,
            own: None,
            keys: Keys::None,
            run: Box::new(run),
        }
    }

    /// Other words people know it by.
    pub fn also(mut self, words: &'static [&'static str]) -> Self {
        self.also = words;
        self
    }

    /// Dimmed when its button would be.
    pub fn when(mut self, ready: bool) -> Self {
        if !ready && matches!(self.readiness, Readiness::Ready) {
            self.readiness = Readiness::Off;
        }
        self
    }

    /// Nothing to do while `so`, which `word` says.
    pub fn unless(mut self, so: bool, word: &'static str) -> Self {
        if so {
            self.readiness = Readiness::Already(word);
        }
        self
    }

    /// Goes on air, or ends something people are watching or that is being
    /// kept. "stream" or "start" alone doesn't come to it first.
    pub fn careful(mut self) -> Self {
        self.careful = true;
        self
    }

    /// Stops, pauses or marks what runs. Never near the top before anything
    /// is typed, however lately it was used.
    pub fn running(mut self) -> Self {
        self.running = true;
        self
    }

    /// Shows or hides something. Enter only does that by itself when its verb
    /// was typed: a source's bare name says nothing about it.
    pub fn by_verb(mut self) -> Self {
        self.verb = true;
        self
    }

    /// Something people do during a show.
    pub fn live(mut self) -> Self {
        self.rank = Rank::Live;
        self
    }

    /// About a scene or source, whose name comes after this many words.
    pub fn about(mut self, words: usize) -> Self {
        self.own = Some(words);
        self
    }

    pub fn properties(mut self) -> Self {
        self.rank = Rank::Properties;
        self.about(0)
    }

    pub fn keys(mut self, keys: &'static str) -> Self {
        self.keys = Keys::App(keys);
        self
    }

    /// The keys bound to one of these actions, whatever its arguments.
    pub fn bound(self, actions: &'static [&'static str]) -> Self {
        self.bound_to(actions, Vec::new())
    }

    pub fn bound_to(mut self, actions: &'static [&'static str], args: Args) -> Self {
        self.keys = Keys::Bound(actions, args);
        self
    }

    fn ready(&self) -> bool {
        matches!(self.readiness, Readiness::Ready)
    }

    fn subject(&self) -> &str {
        self.id
            .rsplit_once('/')
            .map_or(&self.id, |(subject, _)| subject)
    }

    fn where_or_state(&self) -> &str {
        match self.readiness {
            Readiness::Already(word) => word,
            _ => &self.place,
        }
    }
}

fn everything(s: &App) -> Vec<Item> {
    let mut all = Vec::new();
    if s.connected() && s.session.setup.is_some() {
        crate::cover::actions(s, &mut all);
        crate::scenes::actions(s, &mut all);
        crate::controls::actions(s, &mut all);
        crate::canvas::actions(s, &mut all);
        crate::sources::actions(s, &mut all);
        crate::zoom::actions(s, &mut all);
        crate::mixer::actions(s, &mut all);
        crate::controls::transition_actions(s, &mut all);
        crate::cues::actions(s, &mut all);
        crate::library::actions(s, &mut all);
        crate::projectors::actions(s, &mut all);
    }
    let menus = all.len();
    crate::desktop::menu_actions(s, &mut all);
    let mut settings = settings(s);
    // Permissions, Hotkeys and Diagnostics are places the menus go to.
    settings.retain(|setting| {
        let named = |item: &Item| item.name.trim_end_matches('…') == setting.name;
        !all[menus..].iter().any(named)
    });
    all.append(&mut settings);
    crate::controls::exit_action(&mut all);
    all
}

fn settings(s: &App) -> Vec<Item> {
    let mut out = Vec::new();
    for entry in crate::settings::entries(s) {
        if entry.title == entry.page {
            continue;
        }
        let id = entry.id;
        let place = if entry.in_settings() {
            format!("Settings › {}", entry.page).into()
        } else {
            Cow::Borrowed(entry.page)
        };
        let open = move |s: &mut App| crate::settings::open_at(s, id);
        let mut item = Item::new(format!("setting/{id}/open"), entry.title, place, open);
        item.rank = Rank::Setting;
        out.push(item.also(entry.words));
    }
    out
}

/// The rows for what is typed, best first, and whether Enter may take the
/// first one.
fn rows(s: &App, query: &str) -> (Vec<Item>, bool) {
    let mut query = find::Query::new(query);
    let all = everything(s);
    let (mut rows, sure) = if query.is_empty() {
        (untyped(s, all), false)
    } else {
        answers(&mut query, all)
    };
    tell_apart(&mut rows);
    (rows, sure)
}

/// What was used lately, then everything that can be done now.
fn untyped(s: &App, mut all: Vec<Item>) -> Vec<Item> {
    /// Rows before the ones that stop, pause or mark what runs.
    const FIRST: usize = 5;
    all.retain(Item::ready);
    let used = |item: &Item| {
        let mut recent = s.palette.recent.iter().take(RECENT);
        let at = recent.position(|used| !item.running && used == item.subject());
        at.unwrap_or(RECENT)
    };
    all.sort_by_cached_key(used);
    let Some(at) = all.iter().position(|item| item.running) else {
        return all;
    };
    let (running, mut rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|item| item.running);
    let at = at.max(FIRST).min(rest.len());
    rest.splice(at..at, running);
    rest
}

fn answers(query: &mut find::Query, all: Vec<Item>) -> (Vec<Item>, bool) {
    /// More than any other answer gets.
    const NAMED: i32 = 1000;
    struct Answer {
        points: i32,
        rank: Rank,
        score: find::Score,
        item: Item,
    }
    let mut right = false;
    let mut found: Vec<Answer> = all
        .into_iter()
        .filter_map(|item| {
            let score = query.score(&item.name, item.own, item.also, &item.place)?;
            right |= score.how == find::How::Right;
            let mut points = score.points;
            let mut rank = item.rank;
            if score.named && rank == Rank::Live {
                points += NAMED;
            } else if score.named {
                points = points.max(find::START);
                rank = Rank::Named;
            }
            if item.careful && !score.asked {
                points -= 30;
            }
            Some(Answer {
                points,
                rank,
                score,
                item,
            })
        })
        .collect();
    found.retain(|answer| !right || answer.score.how == find::How::Right);
    found.sort_by_key(|a| {
        let points = std::cmp::Reverse(a.points);
        // Scenes and sources stay in their own order, scenes first.
        let length = if a.score.named { 0 } else { a.score.length };
        (!a.item.ready(), points, a.rank, length)
    });
    // What was typed may be so already, down among the dimmed rows: Enter
    // doesn't do something else then. Nor does one vague word end the show
    // when nothing else answers it.
    let vague = query.one_word();
    let sure = found.first().is_some_and(|first| {
        let meant = found.iter().find(|a| !a.item.ready());
        let meant = meant.filter(|a| a.score.asked || a.score.named);
        (first.score.asked || !first.item.careful || !vague)
            && (first.score.verb || !first.item.verb)
            && (!first.item.ready() || meant.is_none_or(|a| a.points <= first.points))
    });
    (found.into_iter().map(|answer| answer.item).collect(), sure)
}

/// Two sources may have one name. Their ids say which is which.
fn tell_apart(rows: &mut [Item]) {
    let mut seen = std::collections::HashMap::new();
    let mut twins = Vec::new();
    for (at, item) in rows.iter().enumerate() {
        if let Some(first) = seen.insert((&item.name, &item.place), at) {
            twins.extend([first, at]);
        }
    }
    twins.sort_unstable();
    twins.dedup();
    for at in twins {
        let item = &mut rows[at];
        if let Some(id) = item.subject().rsplit('/').nth(1).map(str::to_owned) {
            item.place = format!("{} · {id}", item.place).into();
        }
    }
}

fn shown(s: &App) -> Option<&Open> {
    s.palette.open.as_ref().filter(|_| !s.busy_with_dialog())
}

pub fn is_open(s: &App) -> bool {
    shown(s).is_some()
}

pub fn open(s: &mut App) {
    if projectors::active(s) || s.busy_with_dialog() {
        return;
    }
    s.menu = None;
    s.palette.settling = None;
    s.palette.open = Some(Open::default());
    s.palette.rows.take();
}

fn close(s: &mut App) {
    s.palette.open = None;
}

/// The rows as they are on screen.
fn shown_rows(s: &App, query: &str) -> Rc<[Item]> {
    let mut kept = s.palette.rows.borrow_mut();
    kept.get_or_insert_with(|| rows(s, query).0.into()).clone()
}

fn typed(s: &mut App, query: String) {
    let (rows, sure) = rows(s, &query);
    let rows: Rc<[Item]> = rows.into();
    s.palette.rows.replace(Some(rows.clone()));
    let Some(open) = &mut s.palette.open else {
        return;
    };
    let kept = open.chosen.as_ref().filter(|_| open.by_hand);
    let kept = kept.and_then(|id| rows.iter().position(|item| item.id == *id));
    open.by_hand = kept.is_some();
    open.at = kept.unwrap_or(0);
    // Nothing typed says nothing: Enter waits for a word or an arrow.
    open.chosen = rows
        .get(open.at)
        .filter(|_| open.by_hand || sure)
        .map(|item| item.id.clone());
    open.query = query;
}

enum Step {
    By(isize),
    End(bool),
}

fn step(s: &mut App, tx: &mut Tx, step: Step) {
    let Some(open) = shown(s) else { return };
    let rows = shown_rows(s, &open.query);
    let Some(last) = rows.len().checked_sub(1) else {
        return;
    };
    let chosen = open.chosen.as_ref();
    let from = chosen.and_then(|id| rows.iter().position(|item| item.id == *id));
    let at = match (step, from) {
        (Step::End(end), _) => {
            if end {
                last
            } else {
                0
            }
        }
        // Around the ends by pressing again, never by holding.
        (Step::By(1), Some(from)) if from == last && !tx.key_repeat() => 0,
        (Step::By(-1), Some(0)) if !tx.key_repeat() => last,
        (Step::By(by), Some(from)) => from.saturating_add_signed(by).min(last),
        // Its row went away, or nothing was chosen yet.
        (Step::By(by), None) if by > 0 => open.at.min(last),
        (Step::By(_), None) => open.at.checked_sub(1).unwrap_or(last).min(last),
    };
    let id = rows[at].id.clone();
    tx.scroll_into_view_in(VIEW, row_key(&id));
    tx.instant();
    if let Some(open) = &mut s.palette.open {
        open.at = at;
        open.by_hand = true;
        open.chosen = Some(id);
    }
}

/// Do what the row says, as things are now.
fn run(s: &mut App, id: &str, clicked: bool, tx: &mut Tx) {
    let mut now = everything(s);
    let Some(at) = now.iter().position(|item| item.id == id && item.ready()) else {
        return;
    };
    let item = now.swap_remove(at);
    used(s, item.subject());
    s.palette.settling = Some(Settling {
        until: tx.clock() + SETTLE,
        clicked,
        held: !clicked,
    });
    close(s);
    (item.run)(s);
}

pub(crate) fn used(s: &mut App, subject: &str) {
    let recent = &mut s.palette.recent;
    recent.retain(|used| used != subject);
    recent.insert(0, subject.to_owned());
    recent.truncate(RECENT);
}

#[cfg(test)]
pub fn remembered(s: &App) -> &[String] {
    &s.palette.recent
}

#[cfg(test)]
pub fn chosen_row(s: &App) -> Option<String> {
    shown(s)?.chosen.as_deref().map(row_key)
}

/// The rows' names with what stands beside them, and the chosen one's.
#[cfg(test)]
pub fn found(s: &App) -> (Vec<(String, String)>, Option<String>) {
    let open = shown(s).expect("Search is open");
    let (rows, _) = rows(s, &open.query);
    let chosen = open.chosen.as_ref();
    let chosen = chosen.and_then(|id| rows.iter().find(|item| item.id == *id));
    let chosen = chosen.map(|item| item.name.clone());
    let named = |item: &Item| (item.name.clone(), item.where_or_state().to_owned());
    (rows.iter().map(named).collect(), chosen)
}

/// How far down it opens: under what a cover says viewers see.
fn top(s: &App) -> f32 {
    crate::cover::banner_end(s).map_or(TOP, |end| TOP.max(end + 8.))
}

/// The whole rows in sight.
fn page(s: &App) -> usize {
    let room = (s.height * 0.5 - 50.).min(s.height - top(s) - HEAD - PEEK - 8.);
    ((room / ROW) as usize).clamp(5, 12)
}

/// Keys for the palette, wherever focus is in it. The field keeps the ones it
/// edits with.
fn key(s: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    // Enter and the arrows are an input method's until its text is in.
    if s.kit.composing(FIELD) {
        return false;
    }
    let emacs = cfg!(target_os = "macos") && event.mods.ctrl && !event.mods.cmd;
    let letter = match &event.key {
        Key::Text(text) if emacs => text.chars().next(),
        Key::Command(letter) if emacs => Some(*letter),
        _ => None,
    };
    let page = page(s) as isize - 1;
    match event.key {
        Key::Escape => close(s),
        Key::Enter if tx.focused() == Some(FIELD) => {
            let chosen = shown(s).and_then(|open| open.chosen.clone());
            if let Some(id) = chosen.filter(|_| !tx.key_repeat()) {
                run(s, &id, false, tx);
            }
        }
        Key::Down if event.mods.cmd => step(s, tx, Step::End(true)),
        Key::Up if event.mods.cmd => step(s, tx, Step::End(false)),
        Key::Down => step(s, tx, Step::By(1)),
        Key::Up => step(s, tx, Step::By(-1)),
        Key::PageDown => step(s, tx, Step::By(page)),
        Key::PageUp => step(s, tx, Step::By(-page)),
        _ if letter == Some('n') => step(s, tx, Step::By(1)),
        _ if letter == Some('p') => step(s, tx, Step::By(-1)),
        _ => return false,
    }
    true
}

pub fn is_shortcut(event: &KeyEvent) -> bool {
    let mods = event.mods;
    // Control-K cuts to the end of a line on the Mac.
    let alone = !mods.shift && !mods.alt && !mods.logo && !(mods.ctrl && cfg!(target_os = "macos"));
    event.is_command('k') && alone
}

/// Before anything that has focus: the shortcut, and what is left of an Enter
/// the palette took.
pub fn key_first(s: &mut App, event: &KeyEvent, repeat: bool, now: f64) -> bool {
    if event.key == Key::Enter
        && let Some(settling) = &s.palette.settling
    {
        if (settling.held && repeat) || now < settling.until {
            return true;
        }
        s.palette.settling = None;
    }
    if !is_shortcut(event) || projectors::active(s) || s.busy_with_dialog() {
        return false;
    }
    if !repeat {
        if is_open(s) {
            close(s);
        } else {
            open(s);
        }
    }
    true
}

pub fn key_up(s: &mut App, event: &KeyEvent) {
    if event.key == Key::Enter
        && let Some(settling) = &mut s.palette.settling
    {
        settling.held = false;
    }
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    const WAKE: rune::WakeKey = rune::WakeKey::new(u64::from_be_bytes(*b"isopalt1"));
    // A sheet came up over it: a question about closing the window, say.
    let covered = s.palette.open.is_some() && s.busy_with_dialog();
    if covered {
        close(s);
    }
    match &s.palette.settling {
        Some(settling) if now < settling.until => tx.wake_at_key(WAKE, settling.until),
        Some(settling) if !settling.held => {
            let clicked = settling.clicked;
            s.palette.settling = None;
            return covered || clicked;
        }
        _ => {}
    }
    covered
}

fn row_key(id: &str) -> String {
    format!("palette:row:{id}")
}

/// The keys as people read them, for the rows in sight.
fn keys(item: &Item, bindings: &[Binding]) -> Option<String> {
    match &item.keys {
        Keys::None => None,
        Keys::App(keys) => Some(hotkeys::app_keys(keys)),
        Keys::Bound(actions, args) => {
            let bound = |action: &&str| {
                let mut all = bindings.iter();
                all.find(|b| {
                    let same = |(name, id): &(&str, String)| b.args[*name] == id.as_str();
                    b.action == **action && args.iter().all(same)
                })
            };
            actions
                .iter()
                .find_map(bound)
                .map(|b| hotkeys::written(&b.keys))
        }
    }
}

fn line(item: &Item, chosen: bool, keys: Option<String>) -> El {
    let place = item.where_or_state();
    let mut spoken = format!("{}, {place}", item.name);
    if let Some(keys) = &keys {
        spoken.push_str(", ");
        spoken.push_str(keys);
    }
    let ink = if item.ready() { kit::ink() } else { kit::dim() };
    let faded = if item.ready() { 1. } else { 0.55 };
    let line = row()
        .key(row_key(&item.id))
        .role("option")
        .a11y_selected(chosen)
        .aria_disabled(!item.ready())
        .label(spoken)
        .w_full()
        .min_w(0.)
        .h(ROW)
        .px(10.)
        .gap(10.)
        .center_y()
        .radius(6.)
        .motion(rune::Spring::NONE)
        .child(
            kit::label(&item.name)
                .color(ink)
                .opacity(faded)
                .shrink()
                .min_w(0.)
                .truncate_fade(),
        )
        .child(
            kit::muted(place)
                .opacity(faded)
                .grow(1.)
                .shrink_by(4.)
                .min_w(0.)
                .truncate_fade(),
        )
        .children(keys.map(|keys| kit::muted(keys).opacity(faded).shrink_by(0.)));
    let line = if chosen {
        line.fill(kit::selected())
    } else if item.ready() {
        line.hover_fill(kit::hover())
    } else {
        line
    };
    if !item.ready() {
        return line;
    }
    let id = item.id.clone();
    line.on_press(move |s: &mut App, tx: &mut Tx| run(s, &id, true, tx))
}

fn count(n: usize) -> String {
    match n {
        0 => "No results".into(),
        1 => "1 result".into(),
        n => format!("{n} results"),
    }
}

/// The monitors, behind Search until a picture or anything else comes.
pub fn behind_monitors(s: &App, build: impl FnOnce() -> El) -> El {
    behind(s, "stage", s.palette.behind.monitors.get(), build)
}

/// Another part of the window, behind Search until something other than the
/// words typed there or the monitors' pictures changes.
pub fn behind_rest(s: &App, key: &'static str, build: impl FnOnce() -> El) -> El {
    behind(s, key, s.palette.behind.rest.get(), build)
}

fn behind(s: &App, key: &'static str, look: u64, build: impl FnOnce() -> El) -> El {
    if is_open(s) {
        rune::memo(key, look, build)
    } else {
        build()
    }
}

/// Over the window's own content, and never in a projector.
pub fn view(s: &App) -> Vec<El> {
    let mut layers = Vec::new();
    if s.palette.settling.as_ref().is_some_and(|x| x.clicked) {
        // Under where the palette was may be a button that ends the show.
        let rest = el()
            .key("palette:settling")
            .absolute(0., 0.)
            .w_full()
            .h_full();
        layers.push(rest.on_press(|_: &mut App| {}));
    }
    let Some(open) = shown(s) else {
        return layers;
    };
    let rows = shown_rows(s, &open.query);
    let total = rows.len();
    let chosen = open.chosen.clone();
    let bindings: Vec<Binding> = s
        .session
        .setup
        .as_deref()
        .map(|setup: &Setup| setup.hotkeys.usable().0.into_values().collect())
        .unwrap_or_default();
    let field = kit::field(
        FIELD,
        &open.query,
        "Search scenes, sources and settings",
        typed,
    )
    .label("Search")
    .role("combobox")
    .has_popup(HasPopup::Listbox)
    .auto_complete(AutoComplete::List)
    .expanded(total > 0)
    .controls(LIST)
    .active_descendant(chosen.as_deref().map(row_key).unwrap_or_default())
    .autofocus()
    .chain_on_input_change_handler(TxHandler::new(|s: &mut App, tx| {
        let open = s.palette.open.as_ref().filter(|open| open.by_hand);
        match open.and_then(|open| open.chosen.as_ref()) {
            Some(id) => tx.scroll_into_view_in(VIEW, row_key(id)),
            None => tx.scroll_to_instant(VIEW, 0., 0.),
        }
    }))
    // It has focus as long as it is up: the caret says so.
    .no_focus_ring()
    .focus_border(kit::control())
    .hover_border(kit::control())
    .border(1., kit::control());
    let head = row()
        .w_full()
        .gap(8.)
        .center_y()
        .child(field.grow(1.).min_w(0.))
        .children(crate::cover::in_sheet());
    let status = el()
        .key("palette:count")
        .role("status")
        .label(count(total))
        .live_region(LiveRegion::Polite)
        .absolute(0., 0.)
        .size(0., 0.);
    let names = rows.clone();
    let list = if total == 0 {
        row()
            .h(ROW)
            .px(10.)
            .center_y()
            .child(kit::muted("No results").a11y_hidden())
    } else {
        col()
            .key(VIEW)
            .w_full()
            .h(if total > page(s) {
                page(s) as f32 * ROW + PEEK
            } else {
                total as f32 * ROW
            })
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .scroll_edge_fade(FADE)
            .scroll_margin(FADE)
            .child(
                col()
                    .key(LIST)
                    .role("listbox")
                    .label("Results")
                    .w_full()
                    .growth(GrowthSpec::default())
                    .virtual_rows(
                        total,
                        ROW,
                        move |_: &App, at| row_key(&names[at].id).into(),
                        move |_: &App, at| {
                            let item = &rows[at];
                            let chosen = chosen.as_ref() == Some(&item.id);
                            line(item, chosen, keys(item, &bindings))
                        },
                    ),
            )
    };
    let surface = col()
        .key("palette:surface")
        .role("dialog")
        .label("Search")
        .w(560.)
        .max_w_frac(1.)
        .padding(8.)
        .gap(6.)
        .radius(10.)
        .fill(kit::chrome())
        .border(1., rune::Color::srgb(0x333333))
        .on_key_preview(key)
        .modal(true, close)
        .child(head)
        .child(list)
        .child(status);
    layers.push(
        col()
            .key("palette")
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .items_center()
            .pt(top(s))
            .px(16.)
            .instant_entrances()
            .transition_motion(Anim::INSTANT, Curve::tween(0.14, Easing::EASE_OUT))
            .child(surface),
    );
    layers
}
