//! What is wrong with the window as it is drawn now, in sentences.
use rune::{ElementInfo, Pick};

use crate::desk::Desk;

/// Drawn over the rest of the window on purpose. Only what is in the same
/// one can be in each other's way.
const LAYERS: [&str; 7] = [
    "scrim",
    "palette",
    "notice",
    "dropdown",
    "canvas:popup:",
    "canvas:surface",
    "split-",
];
/// With one of these up nothing behind it takes a press.
const MODAL: [&str; 4] = ["scrim", "palette", "dropdown", "canvas:popup:"];
const ROLES: [&str; 13] = [
    "button",
    "checkbox",
    "combobox",
    "editable-combo-box",
    "link",
    "menuitem",
    "menuitemcheckbox",
    "option",
    "radio",
    "slider",
    "switch",
    "tab",
    "textbox",
];
/// Half pixels, and a letter's overhang.
const SLACK: f32 = 1.;
/// Less of a control than this is out of sight, and fewer points than this
/// for words can't show a letter.
const LEAST: f32 = 4.;
const LETTER: f32 = 10.;

struct Look<'a> {
    desk: &'a Desk,
    all: Vec<ElementInfo>,
    /// The layer each element is in, by index.
    layer: Vec<Option<usize>>,
}

fn right(r: [f32; 4], axis: usize) -> f32 {
    r[axis] + r[axis + 2]
}

fn common(a: [f32; 4], b: [f32; 4], axis: usize) -> f32 {
    right(a, axis).min(right(b, axis)) - a[axis].max(b[axis])
}

fn named(e: &ElementInfo, names: &[&str]) -> bool {
    let key = e.key.as_deref().unwrap_or_default();
    names
        .iter()
        .any(|name| key == *name || name.ends_with([':', '-']) && key.starts_with(name))
}

impl Look<'_> {
    fn up(&self, from: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(self.all[from].parent, |&at| self.all[at].parent)
    }

    fn is_control(&self, at: usize) -> bool {
        let e = &self.all[at];
        !e.inert && !e.disabled && (e.focusable || ROLES.contains(&e.role))
    }

    fn is_text(&self, at: usize) -> bool {
        let e = &self.all[at];
        let written = e
            .text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());
        written && e.text_size.is_some() && !self.is_control(at)
    }

    fn is_shown(&self, at: usize) -> bool {
        let e = &self.all[at];
        e.opacity * e.layer_opacity > 0.05 && !e.exiting && !e.virtual_extent
    }

    /// An element as a person would point it out.
    fn name(&self, at: usize) -> String {
        let e = &self.all[at];
        let words = [&e.text, &e.label, &e.accessible_name];
        let words = words.into_iter().flatten().find(|words| !words.is_empty());
        let key = std::iter::once(at)
            .chain(self.up(at))
            .find_map(|at| self.all[at].key.as_deref())
            .unwrap_or("window");
        match words {
            Some(words) => format!("“{words}” ({key})"),
            None => format!("a {} in {key}", e.role),
        }
    }

    /// The first box around it that it sticks out of. What a list scrolls
    /// may go on past its end.
    fn sticks_out(&self, at: usize) -> Option<String> {
        let rect = self.all[at].rect;
        let mut scrolls = [false; 2];
        for up in self.up(at) {
            let e = &self.all[up];
            let drawn = e.effective_fill.is_some_and(|fill| fill.a > 0.05);
            let is_box = e.clips || drawn || e.border_color.is_some() || e.parent.is_none();
            for axis in [0, 1] {
                scrolls[axis] |= e.scroll_axes[axis];
                let out = (e.rect[axis] - rect[axis]).max(right(rect, axis) - right(e.rect, axis));
                if is_box && !scrolls[axis] && out > SLACK {
                    let side = ["wide", "high"][axis];
                    let of = self.name(up);
                    return Some(format!("sticks {out:.0} points out of {of}: too {side}"));
                }
            }
        }
        None
    }

    fn words(&self, at: usize) -> Option<String> {
        let e = &self.all[at];
        let size = e.text_size?;
        let room = |axis: usize| e.rect[axis + 2] - e.inset[axis] - e.inset[axis + 2];
        if e.truncate {
            let none = e.text_cut && room(0) < LETTER;
            return none.then(|| format!("has {:.0} points for its words", room(0)));
        }
        let over = [0, 1].map(|axis| size[axis] - room(axis));
        let over = over[0].max(over[1]);
        (over > SLACK).then(|| format!("is cut off by {over:.0} points without an ellipsis"))
    }

    fn reach(&self, at: usize) -> Option<String> {
        let e = &self.all[at];
        let [x, y, w, h] = e.visible;
        if w < LEAST.min(e.rect[2]) || h < LEAST.min(e.rect[3]) {
            let scrolled = self.up(at).any(|up| self.all[up].scroll_axes != [false; 2]);
            return (!scrolled).then(|| "is out of sight".into());
        }
        let pick = Pick::new().interactive(true);
        let hit = self.desk.rt.element_at_with(x + w / 2., y + h / 2., pick);
        let within = |outer: &str, path: &str| {
            let rest = path.strip_prefix(outer);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        if hit.as_ref().is_some_and(|hit| within(&e.path, hit.path())) {
            return None;
        }
        let other = hit.and_then(|hit| self.all.iter().position(|e| e.path == hit.path()));
        if other.is_some_and(|other| self.is_under_heading(at, other)) {
            return None;
        }
        let other = other.map_or("nothing".into(), |at| self.name(at));
        Some(format!("can’t be clicked: {other} gets the press"))
    }

    /// It can be scrolled out from under the heading that covers it.
    fn is_under_heading(&self, at: usize, other: usize) -> bool {
        let heading = self.layer[other];
        heading != self.layer[at] && heading.is_some_and(|at| self.all[at].stuck_xy != [0.; 2])
    }

    fn problems(&self) -> Vec<String> {
        let modal = |at: &usize| self.layer[*at].is_some_and(|at| named(&self.all[at], &MODAL));
        let over = (0..self.all.len()).any(|at| modal(&at) && self.is_shown(at));
        let notice =
            |at: &usize| self.layer[*at].is_some_and(|at| named(&self.all[at], &["notice"]));
        let content: Vec<usize> = (0..self.all.len())
            .filter(|at| !over || modal(at) || notice(at))
            .filter(|&at| self.is_shown(at) && (self.is_text(at) || self.is_control(at)))
            .collect();
        let mut out = Vec::new();
        for &at in &content {
            let e = &self.all[at];
            if named(e, &["split-"]) {
                continue;
            }
            if e.rect[2] < 1. || e.rect[3] < 1. {
                out.push(format!("{} has no size", self.name(at)));
                continue;
            }
            let wrong = if self.is_text(at) {
                self.words(at)
            } else {
                self.reach(at)
            };
            let wrong = wrong.or_else(|| self.sticks_out(at));
            out.extend(wrong.map(|wrong| format!("{} {wrong}", self.name(at))));
        }
        for (n, &a) in content.iter().enumerate() {
            for &b in &content[n + 1..] {
                let (one, two) = (&self.all[a], &self.all[b]);
                let by = [0, 1].map(|axis| common(one.visible, two.visible, axis));
                if by[0] <= SLACK
                    || by[1] <= SLACK
                    || self.layer[a] != self.layer[b]
                    || self.up(b).any(|up| up == a)
                    || self.up(a).any(|up| up == b)
                {
                    continue;
                }
                let (a, b) = (self.name(a), self.name(b));
                out.push(format!(
                    "{a} and {b} overlap by {:.0}×{:.0} points",
                    by[0], by[1]
                ));
            }
        }
        out
    }
}

fn look(desk: &Desk) -> Look<'_> {
    let all = desk.rt.elements();
    let mut layer: Vec<Option<usize>> = Vec::with_capacity(all.len());
    for (at, e) in all.iter().enumerate() {
        let above = e.parent.and_then(|up| layer.get(up).copied().flatten());
        // A list's heading that stays while its rows go by under it.
        let stuck = e.stuck_xy != [0.; 2];
        layer.push(if stuck || named(e, &LAYERS) {
            Some(at)
        } else {
            above
        });
    }
    Look { desk, all, layer }
}

/// Everything wrong with the window, with its lists at the top and then at
/// their ends.
pub fn problems(desk: &mut Desk) -> Vec<String> {
    let mut out = look(desk).problems();
    let lists: Vec<_> = desk
        .rt
        .elements()
        .into_iter()
        .filter(|e| e.scroll_axes[1] && !e.inert && e.visible[2] > 1. && e.visible[3] > 1.)
        .map(|e| (e.path, e.visible))
        .collect();
    // Down is less.
    let scroll = |desk: &mut Desk, by: f32| {
        for (_, [x, y, w, h]) in &lists {
            desk.rt.wheel(x + w / 2., y + h / 2., by);
        }
        desk.rest();
    };
    if !lists.is_empty() {
        scroll(desk, -1e5);
        out.extend(look(desk).problems());
        out.extend(ends(desk, &lists));
        scroll(desk, 1e5);
    }
    out.sort();
    out.dedup();
    out
}

/// Scrolled as far as it goes, a list shows all of its last control.
fn ends(desk: &Desk, lists: &[(String, [f32; 4])]) -> Vec<String> {
    let look = look(desk);
    let mut out = Vec::new();
    for (path, _) in lists {
        let Some(list) = look.all.iter().position(|e| e.path == *path) else {
            continue;
        };
        let inside = |&at: &usize| {
            let nearest = look.up(at).find(|&up| look.all[up].scroll_axes[1]);
            nearest == Some(list) && look.is_control(at) && look.is_shown(at)
        };
        let bottom = |&at: &usize| right(look.all[at].rect, 1);
        let last = (0..look.all.len())
            .filter(inside)
            .max_by(|a, b| bottom(a).total_cmp(&bottom(b)));
        if let Some(last) = last {
            let e = &look.all[last];
            let hidden = right(e.rect, 1) - right(look.all[list].visible, 1);
            if hidden > SLACK {
                let (name, list) = (look.name(last), look.name(list));
                out.push(format!(
                    "{name} can’t be scrolled into sight: {hidden:.0} points of it stay below {list}"
                ));
            }
        }
    }
    out
}

/// Where everything is: what two windows of one size must agree on.
pub fn places(desk: &Desk) -> Vec<(String, [i32; 4])> {
    let all = desk.rt.elements().into_iter().filter(|e| !e.exiting);
    let place = |e: ElementInfo| (e.path, e.rect.map(|v| v.round() as i32));
    all.map(place).collect()
}
