//! What a viewer would trip over in a scene, measured on its picture and
//! never guessed: text too small for a phone, cut off, covered or too faint
//! against what is really behind it, pictures out of shape, boxes a few
//! pixels out of line. They are notes for whoever changed the scene; nothing
//! is refused for them, and a scene without them isn't therefore good.
//!
//! Text is measured by drawing the scene twice, its letters black and then
//! white: where the two pictures differ is exactly where letters show, and
//! by how much, whatever lies over or under them.

use anyhow::Result;
use isocast_protocol::{
    Blend, Color, Content, ContentKind, Crop, Fit, Scene, SceneItem, Setup, SourceKind, TextAlign,
    TextSource,
};

use crate::compiled::{NodeIds, compile};
use crate::content::{Contents, Sizer};
use crate::data::DataStore;
use crate::gpu::GpuFrame;
use crate::layout::Layouter;
use crate::render::{Affine, place, read_rgb};
use crate::scene::clips;
use crate::snapshot::{Drawing, fit, picture_size};

/// Sizes below are pixels on a canvas whose short side is this. A phone's
/// short side is about 390 points, so 28 of them are 10 points there, the
/// smallest text people read on one.
const SHORT_SIDE: f32 = 1080.0;
const SMALL_TEXT: f32 = 28.0;
/// WCAG's least contrast for large text, and how much of the letters' edge
/// may have less before it is worth a word.
const CONTRAST: f32 = 3.0;
const FAINT_EDGE: f32 = 0.3;
/// How much wider than its shape a picture is drawn before it shows.
const STRETCH: f32 = 1.05;
/// Edges this far apart look like a mistake; closer can't be seen, farther
/// looks meant.
const OUT_OF_LINE: std::ops::RangeInclusive<f32> = 1.6..=8.0;
const OUT_OF_LINE_RANK: u8 = 6;
/// Every two boxes are compared, so only this many are.
const LINED_UP: usize = 300;
/// A picture hanging over another's edge is worth a word once it hides this
/// much of it: a sticker or a logo hides less.
const HANGS_OVER: f32 = 0.04;
/// A picture this close to a corner is in it, and its two gaps are seen
/// together: one half again as wide as the other looks like a mistake.
const CORNER: f32 = 96.0;
const CROOKED: f32 = 1.5;
/// What TikTok, Shorts and Reels all cover of a vertical picture, as shares
/// of its height and width: their bars at the top, caption and comments at
/// the bottom, buttons down the right.
const PHONE_TOP: f32 = 0.11;
const PHONE_BOTTOM: f32 = 0.32;
const PHONE_RIGHT: f32 = 0.11;
/// The long side of the pictures text is measured on.
const MEASURED: u32 = 1280;

/// One thing a viewer would trip over.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// The item, as its ids from the scene down.
    pub item: Vec<String>,
    pub what: String,
    pub fix: String,
    /// Every item it is about: a change to none of them didn't cause it.
    pub about: Vec<Vec<String>>,
    /// The lower, the worse.
    pub rank: u8,
}

/// Left, top, right and bottom.
type Edges = [f32; 4];

/// An item of the scene, placed.
struct Seen<'a> {
    key: Vec<String>,
    item: &'a SceneItem,
    /// Its pixels to the canvas's.
    to_canvas: Affine,
    size: [f32; 2],
    opacity: f32,
    /// An animation moves it, so where it is now says little.
    moving: bool,
    /// It is inside an item that hides what runs over its edge.
    clipped: bool,
    /// What it draws on the canvas: its panel, or its picture; None if it
    /// draws nothing or its picture's size isn't known.
    drawn: Option<Edges>,
    /// The picture's own size.
    natural: Option<[f32; 2]>,
}

/// Text an item shows, and where its letters are.
struct Words {
    /// Its index in the scene's items.
    at: usize,
    settings: TextSource,
    /// The letters' box on the canvas.
    ink: Edges,
    /// The letters' area on the canvas, at their opacity.
    area: f32,
    /// Their size on the canvas.
    size: f32,
    /// Its own box cuts some of them off.
    cut: bool,
}

/// What a viewer would trip over in `setup`'s `scene`, the worst first.
/// Unless it may `draw`, only what needs no picture of the scene: not what
/// covers text or how it stands out.
pub(crate) fn look(
    drawing: &mut Drawing<'_>,
    setup: &Setup,
    scene: &Scene,
    imported: &[(String, GpuFrame)],
    data: &DataStore,
    draw: bool,
) -> Result<Vec<Finding>> {
    let canvas = (setup.canvas.width, setup.canvas.height);
    let mut ids = NodeIds::default();
    let mut contents = Contents::default();
    contents.begin();
    let mut scenes = setup.scenes.clone();
    Layouter::default().resolve(
        &mut scenes,
        canvas,
        &|id: &str| picture_size(setup, imported, id),
        &mut Sizer::new(&mut contents, data),
        &mut ids,
        &mut Vec::new(),
    );
    let compiled = compile(scenes.into(), canvas, &mut ids, None, &[], &mut |_| None);
    let Some(index) = compiled.scene_index(Some(&scene.id)) else {
        return Ok(Vec::new());
    };
    let mut seen = Vec::new();
    let mut nodes = compiled.nodes[compiled.list[index].nodes.clone()].iter();
    walk(
        &compiled.scenes[index].items,
        &mut nodes,
        &Parent::default(),
        &mut |item, contents| natural_size(setup, imported, item, contents, data),
        &mut contents,
        &mut seen,
    );

    let mut words = Vec::new();
    for (at, seen) in seen.iter().enumerate() {
        if let Some(settings) = text_of(setup, seen.item, &mut contents, data) {
            words.extend(letters(at, seen, settings, &mut contents, data));
        }
    }

    let canvas = [canvas.0 as f32, canvas.1 as f32];
    let mut found = Vec::new();
    let shown = if draw && !words.is_empty() {
        Some(Shown::draw(
            drawing, setup, scene, imported, data, &seen, &words,
        )?)
    } else {
        None
    };
    for text in &words {
        let shown = shown.as_ref();
        judge_text(text, &words, &seen, shown, imported, canvas, &mut found);
    }
    judge_pictures(setup, &seen, canvas, &mut found);
    judge_places(setup, &seen, canvas, &mut found);
    judge_lines(&seen, &words, canvas, &mut found);
    judge_typefaces(&seen, &words, &mut found);
    found.sort_by_key(|finding| finding.rank);
    Ok(found)
}

#[derive(Default)]
struct Parent {
    key: Vec<String>,
    opacity: Option<f32>,
    moving: bool,
    clipped: bool,
}

/// Every visible item of `items` and their children, in the order they are
/// drawn.
fn walk<'a>(
    items: &'a [SceneItem],
    nodes: &mut std::slice::Iter<'_, crate::compiled::Node>,
    parent: &Parent,
    natural: &mut dyn FnMut(&SceneItem, &mut Contents) -> Option<[f32; 2]>,
    contents: &mut Contents,
    out: &mut Vec<Seen<'a>>,
) {
    fn skip(items: &[SceneItem], nodes: &mut std::slice::Iter<'_, crate::compiled::Node>) {
        for item in items {
            nodes.next();
            skip(&item.children, nodes);
        }
    }
    for (index, item) in items.iter().enumerate() {
        let Some(node) = nodes.next() else { return };
        let opacity = parent.opacity.unwrap_or(1.0) * item.style.opacity;
        if !item.visible || opacity < 0.05 {
            skip(&item.children, nodes);
            continue;
        }
        let mut key = parent.key.clone();
        key.push(match item.key() {
            Some(id) => id.to_string(),
            None => format!("#{index}"),
        });
        let moving = parent.moving || !item.animations.is_empty();
        let own = natural(item, contents);
        let size = node.size;
        let picture = own.filter(|_| size[0] > 0.0 && size[1] > 0.0).map(|own| {
            let [x, y, w, h] = place(item.fit, item.align, size, cropped(own, item.crop));
            [
                x.max(0.0),
                y.max(0.0),
                (x + w).min(size[0]),
                (y + h).min(size[1]),
            ]
        });
        let panel = item.style.background.as_ref().and_then(Color::rgba);
        let drawn = match (panel, picture) {
            (Some([.., alpha]), _) if alpha > 0.05 && size[0] > 0.0 && size[1] > 0.0 => {
                Some([0.0, 0.0, size[0], size[1]])
            }
            (_, picture) => picture,
        };
        out.push(Seen {
            key: key.clone(),
            item,
            to_canvas: node.transform,
            size,
            opacity,
            moving,
            clipped: parent.clipped,
            drawn: drawn.map(|edges| on_canvas(node.transform, edges)),
            natural: own,
        });
        let inside = Parent {
            key,
            opacity: Some(opacity),
            moving,
            clipped: parent.clipped || clips(item),
        };
        walk(&item.children, nodes, &inside, natural, contents, out);
    }
}

fn cropped([w, h]: [f32; 2], crop: Crop) -> [f32; 2] {
    [
        (w - crop.left.saturating_add(crop.right) as f32).max(1.0),
        (h - crop.top.saturating_add(crop.bottom) as f32).max(1.0),
    ]
}

/// The size of the picture `item` shows, if it is known.
fn natural_size(
    setup: &Setup,
    imported: &[(String, GpuFrame)],
    item: &SceneItem,
    contents: &mut Contents,
    data: &DataStore,
) -> Option<[f32; 2]> {
    let (w, h) = if let Some(source) = item.video_source() {
        picture_size(setup, imported, source)?
    } else if item.scene.is_some() {
        (setup.canvas.width, setup.canvas.height)
    } else {
        let picture = contents.picture(item, data)?.1?;
        (picture.width, picture.height)
    };
    (w > 0 && h > 0).then_some([w as f32, h as f32])
}

/// The box around `edges` of an item once it is on the canvas.
fn on_canvas(to_canvas: Affine, [left, top, right, bottom]: Edges) -> Edges {
    let [a, b, tx, c, d, ty] = to_canvas.0;
    let mut out = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
        let (x, y) = (a * x + b * y + tx, c * x + d * y + ty);
        out = [out[0].min(x), out[1].min(y), out[2].max(x), out[3].max(y)];
    }
    out
}

fn area([left, top, right, bottom]: Edges) -> f32 {
    (right - left).max(0.0) * (bottom - top).max(0.0)
}

fn overlap(a: Edges, b: Edges) -> Edges {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

/// `outer` holds all of `inner`, give or take half a pixel.
fn holds(outer: Edges, inner: Edges) -> bool {
    outer[0] <= inner[0] + 0.5
        && outer[1] <= inner[1] + 0.5
        && outer[2] >= inner[2] - 0.5
        && outer[3] >= inner[3] - 0.5
}

/// It isn't turned (mirroring keeps edges where they are).
fn upright(to_canvas: Affine) -> bool {
    let [_, b, _, c, ..] = to_canvas.0;
    b.abs() < 1e-3 && c.abs() < 1e-3
}

/// The text `item` shows, with its words filled in: its content's, or its
/// text source's where a picture of the same settings stands in for it
/// exactly (it is placed by a rect and has no filters).
fn text_of(
    setup: &Setup,
    item: &SceneItem,
    contents: &mut Contents,
    data: &DataStore,
) -> Option<TextSource> {
    if item.blend != Blend::Normal || item.crop != Crop::default() {
        return None;
    }
    let settings = match (&item.content, item.video_source()) {
        (Some(content), None) => match &content.kind {
            ContentKind::Text(text) => text,
            ContentKind::Image(_) => return None,
        },
        (None, Some(id)) if item.layout.is_none() => {
            let source = setup.source(id)?;
            match &source.kind {
                SourceKind::Text(text) if !source.filters.iter().any(|f| f.enabled) => text,
                _ => return None,
            }
        }
        _ => return None,
    };
    let words = match settings.countdown_seconds {
        Some(seconds) => format!("{}:{:02}", seconds / 60, seconds % 60),
        None => contents.text(settings, data),
    };
    (!words.trim().is_empty()).then(|| TextSource {
        text: Some(words),
        file: None,
        data: None,
        countdown_seconds: None,
        ..settings.clone()
    })
}

/// `item` showing `settings` as content, in the same place.
fn showing(item: &SceneItem, settings: TextSource) -> SceneItem {
    SceneItem {
        id: item.key().map(str::to_string),
        source: None,
        content: Some(Content::text(settings)),
        children: Vec::new(),
        ..item.clone()
    }
}

/// Where `seen`'s letters are: None if it draws none.
fn letters(
    at: usize,
    seen: &Seen<'_>,
    settings: TextSource,
    contents: &mut Contents,
    data: &DataStore,
) -> Option<Words> {
    // Its letters alone: the room around them stays, invisible.
    let clear = || Color("#00000000".into());
    let mut alone = settings.clone();
    alone.color = Color("#ffffff".into());
    alone.background = None;
    if let Some(outline) = &mut alone.outline {
        outline.color = clear();
    }
    if let Some(shadow) = &mut alone.shadow {
        shadow.color = clear();
    }
    let picture = contents
        .picture(&showing(seen.item, alone.clone()), data)?
        .1?;
    let (width, height) = (picture.width as usize, picture.height as usize);
    if width == 0 || height == 0 {
        return None;
    }
    let mut ink = [width, height, 0, 0];
    let mut total = 0.0f32;
    let mut last_row = 0;
    let mut first_row = 0;
    for (y, row) in picture.rgba.chunks_exact(width * 4).enumerate() {
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            let alpha = pixel[3];
            total += f32::from(alpha) / 255.0;
            if alpha > 64 {
                ink = [
                    ink[0].min(x),
                    ink[1].min(y),
                    ink[2].max(x + 1),
                    ink[3].max(y + 1),
                ];
                first_row += usize::from(y == 0);
                last_row += usize::from(y + 1 == height);
            }
        }
    }
    if ink[0] >= ink[2] {
        return None;
    }
    // Letters reach the picture's first or last row only where it cuts
    // them; past its sides, lines are longer than the picture is wide.
    let own = crate::text::size(
        &TextSource {
            width: None,
            height: None,
            ..alone.clone()
        },
        alone.text.as_deref().unwrap_or_default(),
    );
    let too_long = seen.item.layout.is_none()
        && (own.0 > picture.width.saturating_add(1) || own.1 > picture.height.saturating_add(1));

    let picture = [width as f32, height as f32];
    let [x, y, w, h] = place(seen.item.fit, seen.item.align, seen.size, picture);
    let (across, down) = (w / picture[0], h / picture[1]);
    let ink = ink.map(|edge| edge as f32);
    let ink = [
        x + ink[0] * across,
        y + ink[1] * down,
        x + ink[2] * across,
        y + ink[3] * down,
    ];
    let slack = 1.5;
    let over = ink[0] < -slack
        || ink[1] < -slack
        || ink[2] > seen.size[0] + slack
        || ink[3] > seen.size[1] + slack;
    let [a, b, _, c, d, _] = seen.to_canvas.0;
    let grown = (a * d - b * c).abs();
    Some(Words {
        at,
        size: settings.size * down * grown.sqrt(),
        ink: on_canvas(seen.to_canvas, ink),
        area: total * across * down * grown * seen.opacity,
        cut: first_row.max(last_row) > 2 || too_long || over,
        settings,
    })
}

/// The scene with its letters black and with them white, three bytes a
/// pixel.
struct Shown {
    black: Vec<u8>,
    white: Vec<u8>,
    width: usize,
    height: usize,
    /// A canvas pixel's size in these pictures.
    scale: f32,
}

impl Shown {
    fn draw(
        drawing: &mut Drawing<'_>,
        setup: &Setup,
        scene: &Scene,
        imported: &[(String, GpuFrame)],
        data: &DataStore,
        seen: &[Seen<'_>],
        words: &[Words],
    ) -> Result<Self> {
        let canvas = (setup.canvas.width, setup.canvas.height);
        let widest = match canvas {
            (w, h) if h > w => (MEASURED * w).div_ceil(h),
            _ => MEASURED,
        };
        let (width, height) = fit(canvas.0, canvas.1, Some(widest));
        let mut painted = |color: &str| -> Result<Vec<u8>> {
            let mut setup = setup.clone();
            let mut found = None;
            for own in &mut setup.scenes {
                // Everything where it comes to rest, and in its own colours.
                still(&mut own.items);
                if own.id == scene.id {
                    own.filters.clear();
                    for text in words {
                        let seen = &seen[text.at];
                        if let Some(item) = item_at(&mut own.items, &seen.key) {
                            let mut shown = showing(
                                seen.item,
                                TextSource {
                                    color: Color(color.into()),
                                    ..text.settings.clone()
                                },
                            );
                            if item.content.is_some() {
                                shown.rect = item.rect;
                            }
                            shown.animations.clear();
                            shown.children = std::mem::take(&mut item.children);
                            *item = shown;
                        }
                    }
                    found = Some(own.clone());
                }
            }
            let Some(scene) = found else {
                return Ok(vec![0; width as usize * height as usize * 3]);
            };
            let (encoder, target) = drawing.scene(&setup, &scene, imported, Some(widest), data)?;
            read_rgb(drawing.gpu, encoder, &target)
        };
        Ok(Self {
            black: painted("#000000")?,
            white: painted("#ffffff")?,
            width: width as usize,
            height: height as usize,
            scale: width as f32 / canvas.0 as f32,
        })
    }

    /// `edges` of the canvas in these pictures, `around` pixels larger.
    fn within(&self, edges: Edges, around: f32) -> [usize; 4] {
        let at = |edge: f32, most: usize| (edge.max(0.0) as usize).min(most);
        [
            at((edges[0] * self.scale - around).floor(), self.width),
            at((edges[1] * self.scale - around).floor(), self.height),
            at((edges[2] * self.scale + around).ceil(), self.width),
            at((edges[3] * self.scale + around).ceil(), self.height),
        ]
    }

    /// How much of the letters show at a pixel, and what is behind them.
    fn at(&self, x: usize, y: usize) -> (f32, [f32; 3]) {
        let i = (y * self.width + x) * 3;
        let black: [f32; 3] = std::array::from_fn(|c| f32::from(self.black[i + c]) / 255.0);
        let white: [f32; 3] = std::array::from_fn(|c| f32::from(self.white[i + c]) / 255.0);
        let ink = (0..3).map(|c| white[c] - black[c]).sum::<f32>() / 3.0;
        let rest = (1.0 - ink).max(1e-3);
        (ink, black.map(|c| (c / rest).min(1.0)))
    }

    /// The letters that show in `ink`, in canvas pixels.
    fn area(&self, ink: Edges) -> f32 {
        let [left, top, right, bottom] = self.within(ink, 1.0);
        let mut sum = 0.0;
        for y in top..bottom {
            for x in left..right {
                sum += self.at(x, y).0;
            }
        }
        sum / (self.scale * self.scale)
    }

    /// What is behind the letters in `ink`, right around their edges:
    /// `reach` canvas pixels far.
    fn behind(&self, ink: Edges, reach: f32) -> Vec<[f32; 3]> {
        let reach = (reach * self.scale).clamp(1.0, 12.0) as usize;
        let [left, top, right, bottom] = self.within(ink, reach as f32);
        let (w, h) = (right.saturating_sub(left), bottom.saturating_sub(top));
        let pixels: Vec<(f32, [f32; 3])> = (0..w * h)
            .map(|i| self.at(left + i % w, top + i / w))
            .collect();
        // Whether a letter is within reach: along rows, then down columns.
        let mut near = vec![false; w * h];
        for (i, pixel) in pixels.iter().enumerate() {
            if pixel.0 > 0.3 {
                let (x, row) = (i % w, i - i % w);
                near[row + x.saturating_sub(reach)..row + (x + reach + 1).min(w)].fill(true);
            }
        }
        let along = near.clone();
        for (i, _) in along.iter().enumerate().filter(|(_, near)| **near) {
            let (x, y) = (i % w, i / w);
            for y in y.saturating_sub(reach)..(y + reach + 1).min(h) {
                near[y * w + x] = true;
            }
        }
        pixels
            .into_iter()
            .zip(near)
            .filter(|((ink, _), near)| *near && *ink < 0.1)
            .map(|((_, behind), _)| behind)
            .collect()
    }
}

/// Stop every animation, so that what comes in is there.
fn still(items: &mut [SceneItem]) {
    for item in items {
        item.animations.clear();
        still(&mut item.children);
    }
}

fn item_at<'a>(items: &'a mut [SceneItem], key: &[String]) -> Option<&'a mut SceneItem> {
    let (first, rest) = key.split_first()?;
    let index = items
        .iter()
        .enumerate()
        .position(|(index, item)| match item.key() {
            Some(id) => id == first,
            None => *first == format!("#{index}"),
        })?;
    match rest {
        [] => Some(&mut items[index]),
        rest => item_at(&mut items[index].children, rest),
    }
}

/// WCAG's relative luminance of an sRGB colour.
fn luminance(color: [f32; 3]) -> f32 {
    let [r, g, b] = color.map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

/// How well `color` at `opacity` reads on `behind`: the contrast all but the
/// worst fifth has, and the share with too little.
fn reads(color: [f32; 3], opacity: f32, behind: &[[f32; 3]]) -> (f32, f32) {
    let mut all: Vec<f32> = behind
        .iter()
        .map(|&back| {
            let shown = std::array::from_fn(|c| back[c] + (color[c] - back[c]) * opacity);
            contrast(shown, back)
        })
        .collect();
    all.sort_by(f32::total_cmp);
    let low = all.iter().filter(|c| **c < CONTRAST).count();
    (all[all.len() / 5], low as f32 / all.len() as f32)
}

fn judge_text(
    text: &Words,
    words: &[Words],
    seen: &[Seen<'_>],
    shown: Option<&Shown>,
    imported: &[(String, GpuFrame)],
    canvas: [f32; 2],
    found: &mut Vec<Finding>,
) {
    let own = &seen[text.at];
    let unit = canvas[0].min(canvas[1]) / SHORT_SIDE;
    let mut note = |rank, what: String, fix: String, others: Vec<&Seen<'_>>| {
        found.push(Finding {
            item: own.key.clone(),
            what,
            fix,
            about: std::iter::once(own)
                .chain(others)
                .map(|seen| seen.key.clone())
                .collect(),
            rank,
        });
    };

    let past = [
        ("left", -text.ink[0]),
        ("top", -text.ink[1]),
        ("right", text.ink[2] - canvas[0]),
        ("bottom", text.ink[3] - canvas[1]),
    ];
    let (edge, by) = past
        .into_iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .expect("four edges");
    let out = area(overlap(text.ink, [0.0, 0.0, canvas[0], canvas[1]])) <= 0.0;
    if !own.moving && by > 2.0 * unit {
        // Text that is wholly outside was put away there.
        if !out {
            note(
                0,
                format!("the text runs {by:.0} px off the {edge} edge"),
                "make it smaller, wrap it (`wrap_width`) or move it in".into(),
                Vec::new(),
            );
        }
        return;
    }
    let mut readable = true;
    if text.cut {
        note(
            1,
            "its own box cuts the letters off".into(),
            "give it some `padding` or a `line_height` of 1.2, and a box as large as the text"
                .into(),
            Vec::new(),
        );
    } else if !own.moving && text.area > 0.0 {
        let hidden = shown.map_or(0.0, |shown| 1.0 - shown.area(text.ink) / text.area);
        let over = seen[text.at + 1..]
            .iter()
            .filter(|other| other.opacity > 0.3)
            .filter_map(|other| Some((area(overlap(other.drawn?, text.ink)), other)))
            .filter(|(shared, _)| *shared > 0.1 * area(text.ink))
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if hidden > 0.15
            && let Some((_, other)) = over
        {
            readable = false;
            note(
                2,
                format!(
                    "{:?} covers {:.0}% of the text",
                    other.key.join("/"),
                    hidden * 100.0
                ),
                "move one of them, or put the text later in `items` (drawn on top)".into(),
                vec![other],
            );
        } else if hidden > 0.15 && own.clipped {
            readable = false;
            note(
                1,
                "the box it is in cuts the letters off".into(),
                "make that box larger or the text smaller".into(),
                Vec::new(),
            );
        }
        // Two texts on top of each other hide little ink of either.
        for other in words {
            let crossed = area(overlap(other.ink, text.ink));
            let least = area(other.ink).min(area(text.ink));
            if other.at < text.at
                && !seen[other.at].moving
                && other.settings.text != text.settings.text
                && crossed > 0.15 * least
            {
                note(
                    2,
                    format!(
                        "it is on top of the text {:?}",
                        seen[other.at].key.join("/")
                    ),
                    "give each its own place".into(),
                    vec![&seen[other.at]],
                );
            }
        }
    }

    // What is behind it is only known where every picture there is.
    let under: Vec<&Seen<'_>> = seen[..text.at]
        .iter()
        .filter(|other| match other.drawn {
            Some(edges) => area(overlap(edges, text.ink)) > 0.0,
            None => other.item.video_source().is_some(),
        })
        .collect();
    let known = under.iter().all(|other| match other.item.video_source() {
        Some(id) => imported.iter().any(|(source, _)| source == id),
        None => true,
    });
    if readable
        && known
        && let Some(shown) = shown
        && let Some([r, g, b, alpha]) = text.settings.color.rgba()
    {
        // An outline is what its letters stand against, if it can be seen.
        let grown = text.size / text.settings.size;
        let outline = text.settings.outline.as_ref().map(|o| o.width * grown);
        let reach = match outline {
            Some(width) if width > 0.04 * text.size => width.min(0.12 * text.size),
            _ => 0.12 * text.size,
        };
        let behind = shown.behind(text.ink, reach);
        if behind.len() >= 16 {
            let opacity = alpha * own.opacity;
            let (ratio, faint) = reads([r, g, b], opacity, &behind);
            if faint > FAINT_EDGE {
                let better = [("#ffffff", [1.0; 3]), ("#111111", [0.067; 3])]
                    .into_iter()
                    .filter(|(_, color)| reads(*color, 1.0, &behind).1 < 0.02)
                    .max_by(|a, b| {
                        reads(a.1, 1.0, &behind)
                            .0
                            .total_cmp(&reads(b.1, 1.0, &behind).0)
                    });
                note(
                    3,
                    format!("only {ratio:.1}:1 contrast with what is behind it"),
                    match better {
                        Some((hex, _)) => format!("{hex} reads there; aim for 4.5:1"),
                        None => "put a plain, solid panel behind it".into(),
                    },
                    under,
                );
            }
        }
    }

    if text.size < (SMALL_TEXT - 0.5) * unit {
        note(
            4,
            small(text.size, unit),
            format!(
                "make it at least {:.0} px, or leave it out",
                (36.0 * unit).round()
            ),
            Vec::new(),
        );
    }
    if !own.moving && covered_on_phones(text.ink, canvas) > 0.5 {
        note(5, PHONES.into(), phones_fix(canvas), Vec::new());
    }
}

fn small(size: f32, unit: f32) -> String {
    let points = size / unit * 390.0 / SHORT_SIDE;
    format!("its text is {size:.0} px high, about {points:.0} pt on a phone")
}

const PHONES: &str = "phone apps draw their own buttons, captions and chat over it there";

fn phones_fix([width, height]: [f32; 2]) -> String {
    let tens = |px: f32| (px / 10.0).round() * 10.0;
    format!(
        "keep it between {} and {} px from the top, and {} px from the right",
        tens(height * 0.14),
        tens(height * 0.65),
        tens(width * 0.12)
    )
}

/// The share of `edges` phone apps cover, on a canvas shaped for them.
fn covered_on_phones(edges: Edges, [width, height]: [f32; 2]) -> f32 {
    if height < 1.6 * width || area(edges) <= 0.0 {
        return 0.0;
    }
    let (top, bottom) = (height * PHONE_TOP, height * (1.0 - PHONE_BOTTOM));
    let right = width * (1.0 - PHONE_RIGHT);
    let part = |zone| area(overlap(edges, zone)).max(0.0);
    let covered = part([0.0, 0.0, width, top])
        + part([0.0, bottom, width, height])
        + part([right, height * 0.45, width, bottom]);
    covered / area(edges)
}

fn judge_pictures(setup: &Setup, seen: &[Seen<'_>], canvas: [f32; 2], found: &mut Vec<Finding>) {
    let whole = [0.0, 0.0, canvas[0], canvas[1]];
    for own in seen {
        let (Some(drawn), Some(natural)) = (own.drawn, own.natural) else {
            continue;
        };
        let kind = own
            .item
            .video_source()
            .and_then(|id| setup.source(id))
            .map(|source| &source.kind);
        // One colour has no shape.
        if matches!(kind, Some(SourceKind::Color(_))) {
            continue;
        }
        let mut note = |rank, what: String, fix: String| {
            found.push(Finding {
                item: own.key.clone(),
                what,
                fix,
                about: vec![own.key.clone()],
                rank,
            });
        };
        let shape = cropped(natural, own.item.crop);
        if matches!(own.item.fit, Fit::Legacy | Fit::Stretch)
            && own.size[0] > 0.0
            && own.size[1] > 0.0
        {
            let wider = (own.size[0] / shape[0]) / (own.size[1] / shape[1]);
            let (by, way) = match wider {
                w if w >= 1.0 => (w, "wider"),
                w => (1.0 / w, "taller"),
            };
            if by > STRETCH {
                note(
                    3,
                    format!("the picture is stretched {:.0}% {way}", (by - 1.0) * 100.0),
                    "set `fit` to \"contain\" (all of it) or \"cover\" (fills the box)".into(),
                );
            }
        }
        if let Some(SourceKind::Chat(chat)) = kind {
            let [.., down] = place(own.item.fit, own.item.align, own.size, shape);
            let [a, b, _, c, d, _] = own.to_canvas.0;
            let grown = (a * d - b * c).abs().sqrt();
            let size = chat.text_size as f32 * down / shape[1] * grown;
            let unit = canvas[0].min(canvas[1]) / SHORT_SIDE;
            if size < (SMALL_TEXT - 0.5) * unit {
                note(
                    4,
                    small(size, unit),
                    format!(
                        "raise the chat's `text_size` until it shows at {:.0} px or more",
                        SMALL_TEXT * unit
                    ),
                );
            }
        }
        if own.moving || !upright(own.to_canvas) {
            continue;
        }
        // A box hanging over an edge, not one that fills the canvas's width
        // or height, nor one cut to another shape by its filters.
        let spans = (drawn[0] <= 1.0 && drawn[2] >= canvas[0] - 1.0)
            || (drawn[1] <= 1.0 && drawn[3] >= canvas[1] - 1.0);
        let keyed = own.item.video_source().is_some_and(|id| {
            setup
                .source(id)
                .is_some_and(|source| source.filters.iter().any(|filter| filter.enabled))
        });
        let is_text = matches!(kind, Some(SourceKind::Text(_)))
            || matches!(
                own.item.content.as_ref().map(|c| &c.kind),
                Some(ContentKind::Text(_))
            );
        let outside = 1.0 - area(overlap(drawn, whole)) / area(drawn).max(1.0);
        if !spans && !keyed && !is_text && (0.02..0.95).contains(&outside) {
            note(
                0,
                format!("{:.0}% of it is off the canvas", outside * 100.0),
                "move it in or make it smaller".into(),
            );
        }
        let matters = matches!(kind, Some(SourceKind::Camera(_) | SourceKind::Chat(_)))
            && area(drawn) < 0.6 * area(whole);
        if matters && covered_on_phones(drawn, canvas) > 0.5 {
            note(5, PHONES.into(), phones_fix(canvas));
        }
    }
}

/// Pictures that hang over another's edge, and ones not quite in a corner.
fn judge_places(setup: &Setup, seen: &[Seen<'_>], canvas: [f32; 2], found: &mut Vec<Finding>) {
    let unit = canvas[0].min(canvas[1]) / SHORT_SIDE;
    // Words sit where their line does: a strip along an edge, say.
    let is_picture = |own: &Seen<'_>| {
        let source = own.item.video_source().and_then(|id| setup.source(id));
        source.is_some_and(|source| !matches!(source.kind, SourceKind::Text(_)))
    };
    let pictures: Vec<(&Seen<'_>, Edges)> = seen
        .iter()
        .filter(|own| is_picture(own) && !own.moving && upright(own.to_canvas))
        .filter_map(|own| Some((own, own.drawn?)))
        .collect();
    for (i, (own, edges)) in pictures.iter().enumerate() {
        let under = pictures[..i].iter().find(|(_, under)| {
            !holds(*under, *edges)
                && !holds(*edges, *under)
                && area(overlap(*under, *edges)) > HANGS_OVER * area(*under)
        });
        if let Some((other, under)) = under {
            let name = other.key.join("/");
            found.push(Finding {
                item: own.key.clone(),
                what: format!(
                    "it hangs over the edge of {name:?} and covers {:.0}% of it",
                    100.0 * area(overlap(*under, *edges)) / area(*under)
                ),
                fix: format!("put it beside {name:?}, touching nothing"),
                about: vec![own.key.clone(), other.key.clone()],
                rank: 3,
            });
            continue;
        }
        let nearer = |start: (&'static str, f32), end: (&'static str, f32)| {
            if start.1 <= end.1 { start } else { end }
        };
        let across = nearer(("left", edges[0]), ("right", canvas[0] - edges[2]));
        let down = nearer(("top", edges[1]), ("bottom", canvas[1] - edges[3]));
        let (least, most) = (across.1.min(down.1), across.1.max(down.1));
        if least > 1.0 && most < CORNER * unit && most > CROOKED * least {
            found.push(Finding {
                item: own.key.clone(),
                what: format!(
                    "it is {:.0} px from the {} edge and {:.0} from the {}",
                    across.1, across.0, down.1, down.0
                ),
                fix: "give it the same gap to both, the one other things have".into(),
                about: vec![own.key.clone()],
                rank: OUT_OF_LINE_RANK,
            });
        }
    }
}

/// Boxes whose edges nearly line up: side by side by their tops and bottoms,
/// one above the other by their sides.
fn judge_lines(seen: &[Seen<'_>], words: &[Words], canvas: [f32; 2], found: &mut Vec<Finding>) {
    let unit = canvas[0].min(canvas[1]) / SHORT_SIDE;
    struct Block<'a> {
        own: &'a Seen<'a>,
        edges: Edges,
        /// Text lines up by the side it starts from.
        text: Option<TextAlign>,
    }
    let blocks: Vec<Block<'_>> = seen
        .iter()
        .enumerate()
        .filter(|(_, own)| !own.moving && upright(own.to_canvas))
        .filter_map(|(at, own)| {
            let text = words.iter().find(|text| text.at == at);
            let edges = own.drawn?;
            let whole = area(edges) >= 0.95 * canvas[0] * canvas[1];
            let thin = (edges[2] - edges[0]).min(edges[3] - edges[1]) < 24.0 * unit;
            (!whole && !thin).then_some(Block {
                own,
                edges,
                text: text.map(|text| text.settings.align),
            })
        })
        .take(LINED_UP)
        .collect();
    for (i, a) in blocks.iter().enumerate() {
        for b in &blocks[i + 1..] {
            if holds(a.edges, b.edges) || holds(b.edges, a.edges) {
                continue;
            }
            let beside = a.edges[2] <= b.edges[0] + 1.0 || b.edges[2] <= a.edges[0] + 1.0;
            let stacked = a.edges[3] <= b.edges[1] + 1.0 || b.edges[3] <= a.edges[1] + 1.0;
            let texts = a.text.is_some() || b.text.is_some();
            // Text far away starts where it likes.
            let apart = (b.edges[1] - a.edges[3]).max(a.edges[1] - b.edges[3]);
            if texts && apart > 96.0 * unit {
                continue;
            }
            let sided = |side| {
                [a.text, b.text]
                    .into_iter()
                    .flatten()
                    .all(|align| align == side)
            };
            let sides = [
                ("left", 0, stacked && sided(TextAlign::Left)),
                ("right", 2, stacked && sided(TextAlign::Right)),
                ("top", 1, beside && !texts),
                ("bottom", 3, beside && !texts),
            ];
            let off = |edge: usize| (a.edges[edge] - b.edges[edge]).abs() / unit;
            // Lined up by one edge is lined up.
            if sides
                .iter()
                .any(|(_, edge, asked)| *asked && off(*edge) < 1.0)
            {
                continue;
            }
            let Some((side, edge, _)) = sides
                .into_iter()
                .find(|(_, edge, asked)| *asked && OUT_OF_LINE.contains(&off(*edge)))
            else {
                continue;
            };
            // One nudge at a time: moving it may settle the rest.
            if found
                .iter()
                .any(|f| f.rank == OUT_OF_LINE_RANK && f.item == b.own.key)
            {
                continue;
            }
            found.push(Finding {
                item: b.own.key.clone(),
                what: format!(
                    "its {side} edge is {:.0} px from lining up with {:?}",
                    (a.edges[edge] - b.edges[edge]).abs(),
                    a.own.key.join("/")
                ),
                fix: format!("put both at {:.0}", a.edges[edge]),
                about: vec![b.own.key.clone(), a.own.key.clone()],
                rank: OUT_OF_LINE_RANK,
            });
        }
    }
}

fn judge_typefaces(seen: &[Seen<'_>], words: &[Words], found: &mut Vec<Finding>) {
    let mut faces: Vec<(String, &str)> = Vec::new();
    for text in words {
        let face = family(&text.settings.font);
        if !faces.iter().any(|(known, _)| *known == face) {
            faces.push((face, &text.settings.font));
        }
    }
    if let (3.., Some(last)) = (faces.len(), words.last()) {
        let names: Vec<&str> = faces.iter().map(|(_, name)| *name).collect();
        found.push(Finding {
            item: seen[last.at].key.clone(),
            what: format!(
                "the scene mixes {} typefaces: {}",
                names.len(),
                names.join(", ")
            ),
            fix: "use one of them for everything".into(),
            about: words.iter().map(|text| seen[text.at].key.clone()).collect(),
            rank: 7,
        });
    }
}

/// A font's family, whatever weight or cut its name asks for.
fn family(font: &str) -> String {
    const CUTS: &[&str] = &[
        "thin",
        "extralight",
        "light",
        "regular",
        "book",
        "medium",
        "semibold",
        "demibold",
        "demi",
        "bold",
        "extrabold",
        "heavy",
        "black",
        "italic",
        "display",
        "text",
    ];
    let lower = font.trim().to_lowercase();
    let mut name: Vec<&str> = lower.split([' ', '-']).collect();
    while name.len() > 1 && CUTS.contains(name.last().expect("not empty")) {
        name.pop();
    }
    name.join(" ")
}
