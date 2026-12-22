//! The search in Settings: the rows of every page that match, still live.
use std::collections::HashSet;

use rune::{El, col, row};

use super::entries::{Entry, Place, all};
use super::rows::{Group, at, button, setting};
use super::{App, Draft, Page, groups, kit, leave, open_page, rows, visible_row};

pub(super) struct Query(Vec<String>);

fn title(id: &str) -> &'static str {
    all()
        .iter()
        .find(|entry| entry.id == id)
        .map_or("", |entry| entry.title)
}

/// "H.264" and "h264" are the same word, "mic/aux" is two.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('.', "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Query {
    pub(super) fn new(text: &str) -> Option<Self> {
        let words = words(text);
        (!words.is_empty()).then_some(Self(words))
    }

    /// Every word typed starts a word in one of the texts.
    fn finds<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> bool {
        let known: Vec<_> = texts.into_iter().flat_map(words).collect();
        self.0
            .iter()
            .all(|typed| known.iter().any(|word| word.starts_with(typed.as_str())))
    }

    fn finds_entry(&self, entry: &Entry) -> bool {
        self.finds(
            [entry.title, entry.page]
                .into_iter()
                .chain(entry.words.iter().copied()),
        )
    }

    /// Leaves the rows that match, and what they belong to.
    fn keep(&self, page: Page, group: &mut Group, wanted: &HashSet<&str>) {
        let mut shown: Vec<bool> = group
            .rows
            .iter()
            .map(|row| {
                let title = title(row.id);
                // The Hotkeys page has this one too, and only one can show.
                row.id != "cover/hotkey"
                    && ((row.name.is_empty() && wanted.contains(row.id))
                        || self.finds([
                            page.name(),
                            group.title.as_str(),
                            title,
                            row.name.as_str(),
                        ]))
            })
            .collect();
        // The words fit the setting but none of the names: show them all.
        for id in wanted {
            let rows = || (0..group.rows.len()).filter(|&i| group.rows[i].id == *id);
            if *id != "cover/hotkey" && !rows().any(|i| shown[i]) {
                rows().for_each(|i| shown[i] = true);
            }
        }
        for lead in (0..shown.len()).filter(|&i| group.rows[i].lead) {
            let about = group.rows[lead + 1..]
                .iter()
                .position(|row| row.lead)
                .map_or(shown.len(), |n| lead + 1 + n);
            shown[lead] |= shown[lead + 1..about].contains(&true);
        }
        if shown.contains(&false) {
            group.hints.clear();
        }
        let mut shown = shown.into_iter();
        group.rows.retain(|_| shown.next().unwrap_or_default());
        group.action = None;
    }
}

fn found(s: &App, d: &Draft, query: &Query) -> Vec<(Page, Group)> {
    // A setting that is switched off is found through what switches it on.
    let wanted: HashSet<_> = super::entries(s)
        .iter()
        .filter(|entry| query.finds_entry(entry))
        .map(|entry| (entry.id, visible_row(d, entry.id)))
        // Only an added destination has these, and none is chosen.
        .filter(|(id, row)| *id != "stream/own" || id == row)
        .map(|(_, row)| row)
        .collect();
    let mut found = vec![];
    for page in Page::all() {
        for mut group in groups(s, d, page) {
            query.keep(page, &mut group, &wanted);
            if !group.rows.is_empty() {
                found.push((page, group));
            }
        }
    }
    // Called what was typed first, then what only has to do with it.
    found.sort_by_key(|(_, group)| {
        !group
            .rows
            .iter()
            .any(|row| query.finds([title(row.id), row.name.as_str()]))
    });
    found
}

/// Settings that have a window of their own.
fn elsewhere(s: &App, query: &Query) -> Option<Group> {
    let rows: Vec<_> = super::entries(s)
        .into_iter()
        .filter(|entry| query.finds_entry(entry))
        .filter_map(|entry| {
            let Place::Window(link) = entry.place else {
                return None;
            };
            let key = format!("settings/elsewhere/{}", entry.id);
            let open = button(key, format!("{}…", link.name), move |s| leave(s, link));
            Some(at(entry.id, setting(entry.title, open)))
        })
        .collect();
    (!rows.is_empty()).then(|| Group::new("Elsewhere", rows))
}

pub(super) fn view(s: &App, d: &Draft, query: &Query) -> El {
    let mut places = vec![];
    let mut groups = vec![];
    for (page, group) in found(s, d, query) {
        places.push(Some((page, group.rows[0].id)));
        groups.push(group);
    }
    groups.extend(elsewhere(s, query));
    places.resize(groups.len(), None);
    if groups.is_empty() {
        return col().child(kit::muted(format!(
            "Nothing in Settings matches “{}”.",
            s.settings.query.trim()
        )));
    }
    rows::stack(groups, None, move |index, group| {
        let title = kit::title(&group.title);
        let Some((page, id)) = places[index] else {
            return title;
        };
        let name = page.name();
        let mut place = row().center_y().gap(6.0);
        if name != group.title {
            place = place
                .child(kit::title(name).color(kit::dim()))
                .child(kit::title("›").color(kit::dim()));
        }
        place
            .child(title)
            .key(format!("settings/found/{index}"))
            .role("button")
            .label(format!("{}: open {name}", group.title))
            .focusable(true)
            .tab_always(true)
            .press_on_return()
            .focus_ring(1.0, 2.0, kit::accent())
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut App| open_page(s, page, Some(id)))
    })
}
