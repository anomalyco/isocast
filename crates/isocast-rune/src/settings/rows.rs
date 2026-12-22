//! What a page is made of. Every row belongs to an entry, so the search, a
//! link or the command palette can find it.
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::str::FromStr;

use rune::{El, col, el, row};

use super::{App, Draft, change, edit, kit};

pub(crate) struct Row {
    pub(super) id: &'static str,
    /// Which one it is, where an entry has a row for each source or key.
    pub(super) name: String,
    /// The rows after it are about it, so a search shows it with them.
    pub(super) lead: bool,
    el: El,
}

impl Row {
    pub(crate) fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub(super) fn lead(mut self) -> Self {
        self.lead = true;
        self
    }
}

pub(crate) fn at(id: &'static str, el: El) -> Row {
    Row {
        id,
        name: String::new(),
        lead: false,
        el,
    }
}

pub(crate) struct Group {
    pub(super) title: String,
    pub(super) action: Option<El>,
    pub(super) rows: Vec<Row>,
    pub(super) hints: Vec<El>,
}

impl Group {
    pub(crate) fn new(title: impl Into<String>, rows: impl IntoIterator<Item = Row>) -> Self {
        Self {
            title: title.into(),
            action: None,
            rows: rows.into_iter().collect(),
            hints: vec![],
        }
    }

    pub(super) fn action(mut self, action: impl Into<Option<El>>) -> Self {
        self.action = action.into();
        self
    }

    pub(super) fn hint(self, text: impl Into<String>) -> Self {
        self.note(hint(text))
    }

    pub(crate) fn note(mut self, note: El) -> Self {
        self.hints.push(note);
        self
    }

    pub(crate) fn push(&mut self, row: Row) {
        self.rows.push(row);
    }
}

/// Lays the groups out under each other. The rows of `marked` are tinted.
pub(super) fn stack<'a>(
    groups: impl IntoIterator<Item = Group>,
    marked: impl Into<Option<&'a str>>,
    heading: impl Fn(usize, &Group) -> El,
) -> El {
    let marked = marked.into();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut page = col().min_w(0.0).gap(10.0);
    for (index, mut group) in groups.into_iter().enumerate() {
        let mut section = col().min_w(0.0);
        if !group.title.is_empty() {
            let action = group.action.take();
            section.push_child(
                row()
                    .min_h(32.0)
                    .center_y()
                    .justify_between()
                    .child(heading(index, &group))
                    .children(action),
            );
        }
        let mut rows = col().min_w(0.0).gap(1.0).clip_rounded(6.0);
        for Row { id, el, .. } in group.rows {
            let count = seen.entry(id).or_default();
            let key = match *count {
                0 => format!("settings/row/{id}"),
                n => format!("settings/row/{id}/{n}"),
            };
            *count += 1;
            rows.push_child(
                col()
                    .key(key)
                    .min_w(0.0)
                    .child(el)
                    .child(tint(marked == Some(id))),
            );
        }
        page.push_child(section.child(rows).children(group.hints));
    }
    page
}

/// Always there, so it fades out instead of vanishing.
fn tint(on: bool) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(kit::accent().alpha(if on { 0.16 } else { 0.0 }))
        .a11y_hidden()
        .inert()
}

/// Several bands that belong together.
pub(super) fn bands(bands: impl IntoIterator<Item = El>) -> El {
    col().min_w(0.0).gap(1.0).children(bands)
}

pub(crate) fn band() -> El {
    row()
        .min_h(32.0)
        .min_w(0.0)
        .px(10.0)
        .py(3.0)
        .center_y()
        .gap(8.0)
        .fill(kit::control())
}

pub(super) fn setting(label: &str, control: El) -> El {
    band()
        .child(kit::muted(label).w(146.0).wrap_anywhere())
        .child(
            row()
                .w(0.0)
                .grow(1.0)
                .min_w(0.0)
                .justify_end()
                .center_y()
                .child(control),
        )
}

pub(super) fn hint(text: impl Into<String>) -> El {
    kit::muted(text).wrap_anywhere().pt(6.0)
}

/// A button on a band, which has a plain button's own colour.
pub(super) fn button(
    key: impl Into<String>,
    label: impl Into<String>,
    action: impl Fn(&mut App) + 'static,
) -> El {
    kit::button(key, label, action)
        .h(26.0)
        .px(10.0)
        .fill(kit::chrome())
        .hover_fill(kit::hover())
}

pub(super) fn toggle(
    key: &str,
    label: impl Into<String>,
    on: bool,
    set: impl Fn(&mut Draft, bool) + 'static,
) -> El {
    band().child(
        kit::toggle(format!("settings/{key}"), label, on, move |s| {
            change(s, |d| set(d, !on))
        })
        .min_w(0.0)
        .shrink(),
    )
}

pub(super) fn choice(
    key: impl Into<String>,
    name: impl Into<String>,
    selected: bool,
    action: impl Fn(&mut App) + 'static,
) -> El {
    let key: String = key.into();
    let name = name.into();
    row()
        .key(key)
        .min_h(25.0)
        .max_w_frac(1.0)
        .px(8.0)
        .center_y()
        .radius(5.0)
        .fill(if selected {
            kit::selected()
        } else {
            kit::inset()
        })
        .hover_fill(if selected {
            kit::selected()
        } else {
            kit::hover()
        })
        .role("button")
        .label(name.clone())
        .checked(selected)
        .focusable(true)
        .tab_always(true)
        .press_on_return()
        .focus_ring(1.0, -1.0, kit::accent())
        .on_press(action)
        .child(
            kit::label(name)
                .color(if selected { kit::accent() } else { kit::ink() })
                .truncate(),
        )
}

pub(super) fn choices<T: Copy + PartialEq + 'static, L: Into<String>>(
    key: &str,
    selected: Option<T>,
    options: impl IntoIterator<Item = (T, L)>,
    set: impl Fn(&mut Draft, T) + 'static,
) -> El {
    let set = Rc::new(set);
    row()
        .min_w(0.0)
        .shrink()
        .flex_wrap()
        .justify_end()
        .gap(3.0)
        .children(options.into_iter().enumerate().map(|(i, (value, name))| {
            let set = set.clone();
            choice(
                format!("settings/{key}/{i}"),
                name,
                Some(value) == selected,
                move |s| change(s, |d| set(d, value)),
            )
        }))
}

/// Where a number is: its entry, its key and its name in messages.
#[derive(Clone, Copy)]
pub(super) struct Field<'a>(pub &'static str, pub &'a str, pub &'a str);

pub(super) fn number<T>(
    d: &Draft,
    field: Field,
    value: T,
    bounds: RangeInclusive<T>,
    set: impl Fn(&mut Draft, T) + 'static,
) -> El
where
    T: FromStr + PartialOrd + std::fmt::Display + 'static,
{
    let hint = field.2;
    numeric(d, field, Some(value), bounds, hint, move |d, value| {
        value.map(|value| set(d, value)).is_some()
    })
}

/// A number the engine picks while the field is empty.
pub(super) fn optional<T>(
    d: &Draft,
    field: Field,
    value: Option<T>,
    bounds: RangeInclusive<T>,
    set: impl Fn(&mut Draft, Option<T>) + 'static,
) -> El
where
    T: FromStr + PartialOrd + std::fmt::Display + 'static,
{
    numeric(d, field, value, bounds, "Auto", move |d, value| {
        set(d, value);
        true
    })
}

fn numeric<T>(
    d: &Draft,
    Field(id, key, label): Field,
    value: Option<T>,
    bounds: RangeInclusive<T>,
    empty: &str,
    // Whether the setting takes the value; `None` is an empty field.
    set: impl Fn(&mut Draft, Option<T>) -> bool + 'static,
) -> El
where
    T: FromStr + PartialOrd + std::fmt::Display + 'static,
{
    let key = key.to_string();
    let raw = d.invalid.get(&key).map_or_else(
        || value.map(|value| value.to_string()).unwrap_or_default(),
        |invalid| invalid.raw.clone(),
    );
    let message = format!(
        "{label}: enter a number from {} to {}.",
        bounds.start(),
        bounds.end()
    );
    let bad = d.invalid.contains_key(&key);
    let input = kit::field(format!("settings/{key}"), &raw, empty, move |s, text| {
        edit(s, |d| {
            let typed = text.trim();
            let value = typed
                .parse::<T>()
                .ok()
                .filter(|n| bounds.contains(n) && !typed.ends_with('.'));
            let known = value.is_some() || typed.is_empty();
            if known && set(d, value) {
                d.invalid.remove(&key);
            } else {
                let message = message.clone();
                let invalid = super::Invalid {
                    raw: text,
                    message,
                    id,
                };
                d.invalid.insert(key.clone(), invalid);
            }
        })
    })
    .label(label)
    .select_all_on_focus(true);
    let input = if bad {
        input.border(1.0, kit::danger_color())
    } else {
        input
    };
    row().w(88.0).child(input)
}

pub(super) fn units(input: El, unit: &str) -> El {
    row()
        .center_y()
        .gap(6.0)
        .child(input)
        .child(kit::muted(unit))
}

pub(super) fn size(width: El, height: El) -> El {
    row()
        .center_y()
        .gap(6.0)
        .child(width)
        .child(kit::muted("×"))
        .child(height)
        .child(kit::muted("px"))
}
