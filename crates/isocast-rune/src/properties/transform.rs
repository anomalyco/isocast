//! Placement belongs to an occurrence, not the source shared between scenes.
use isocast_protocol::{Align, Border, CanvasId, Color, Fit, Radius, Rect, SceneItem, Shadow};
use rune::{El, row};
use serde_json::{Value, json};

use super::{changes, choice, fields, form, input, line, schema, section};
use crate::{App, kit, model, session::Selection};

pub(super) struct Item {
    pub name: String,
    pub locked: bool,
    canvas: CanvasId,
    selection: Selection,
    original: SceneItem,
    draft: SceneItem,
    parent: [u32; 2],
    natural: [u32; 2],
    anchor: Align,
}

fn has_picture(item: &SceneItem) -> bool {
    item.source.is_some() || item.scene.is_some() || item.content.is_some()
}

impl Item {
    pub fn selected(s: &App, source: &str) -> Option<Self> {
        let selection = s.session.selection.clone()?;
        if s.session.editing_scene().as_ref() != Some(&selection.scene) {
            return None;
        }
        let setup = s.session.edited_setup()?;
        let scene = model::find_scene(setup, &selection.scene)?;
        let chain = model::item_chain(scene, &selection.path)?;
        let (&item, parents) = chain.split_last()?;
        if !source.is_empty() && item.source.as_deref() != Some(source) {
            return None;
        }
        let canvas = [setup.canvas.width, setup.canvas.height];
        let parent = parents
            .last()
            .and_then(|i| i.rect)
            .map_or(canvas, |r| [r.width, r.height]);
        let natural = item
            .source
            .as_deref()
            .and_then(|id| super::picture_size(s, id))
            .or_else(|| item.scene.as_ref().map(|_| canvas))
            .or_else(|| item.rect.map(|r| [r.width, r.height]))
            .unwrap_or(parent);
        Some(Self {
            name: model::item_label(setup, item),
            locked: chain.iter().any(|i| i.locked),
            canvas: s.session.edit_canvas(),
            selection,
            original: item.clone(),
            draft: item.clone(),
            parent,
            natural,
            anchor: Align::TopLeft,
        })
    }

    pub fn dirty(&self) -> bool {
        self.draft != self.original
    }

    pub fn commit(&mut self) {
        self.original = self.draft.clone();
    }

    pub fn patch(&self, s: &App) -> Result<Value, String> {
        let stale = "The selected item changed. Revert to reload its transform.";
        if self.locked
            || self.canvas != s.session.edit_canvas()
            || s.session.editing_scene().as_ref() != Some(&self.selection.scene)
            || s.session.selection.as_ref() != Some(&self.selection)
        {
            return Err(stale.into());
        }
        s.session
            .selected(|scene, chain| {
                let current = *chain.last()?;
                if current.source != self.original.source
                    || current.scene != self.original.scene
                    || chain.iter().any(|i| i.locked)
                {
                    return None;
                }
                let before = json!(self.original);
                let delta = changes(&before, &json!(self.draft));
                let now = json!(current);
                if delta.keys().any(|k| now[k] != before[k]) {
                    return None;
                }
                crate::canvas::item_patch(s, scene, chain, Value::Object(delta))
            })
            .flatten()
            .ok_or_else(|| stale.into())
    }

    pub fn reset(&mut self) {
        if self.locked {
            return;
        }
        if self.draft.rect.is_some() {
            let [width, height] = self.natural;
            self.draft.rect = Some(Rect {
                x: 0,
                y: 0,
                width,
                height,
            });
        }
        self.draft.crop = Default::default();
        self.draft.style.transform = Default::default();
        if has_picture(&self.draft) {
            self.draft.fit = Fit::None;
            self.draft.align = Align::Center;
        }
        self.anchor = Align::TopLeft;
    }

    // With no bounding box, the rect remains the picture's natural size.
    // Display its scaled dimensions and move it about the selected anchor.
    fn geometry(&self) -> [f64; 4] {
        let rect = model::rect_of(&self.draft);
        let [ax, ay] = self.anchor.factors().map(f64::from);
        let [w, h] = [rect.width, rect.height].map(f64::from);
        let [x, y] = [rect.x, rect.y].map(f64::from);
        if self.draft.fit != Fit::None {
            return [x + ax * w, y + ay * h, w, h];
        }
        let t = &self.draft.style.transform;
        let [tx, ty] = t.translate.map(f64::from);
        let scale = f64::from(t.scale);
        [
            x + w / 2. + tx + (ax - 0.5) * w * scale,
            y + h / 2. + ty + (ay - 0.5) * h * scale,
            w * scale,
            h * scale,
        ]
    }

    fn geometry_change(&mut self, axis: usize, value: f64) {
        let [mut x, mut y, _, _] = self.geometry();
        let Some(rect) = &mut self.draft.rect else {
            return;
        };
        match axis {
            0 => x = value,
            1 => y = value,
            2 | 3 if self.draft.fit == Fit::None => {
                let side = if axis == 2 { rect.width } else { rect.height };
                self.draft.style.transform.scale = (value / f64::from(side.max(1))) as f32;
            }
            2 => rect.width = value.round().max(1.) as u32,
            _ => rect.height = value.round().max(1.) as u32,
        }
        let [new_x, new_y, ..] = self.geometry();
        if let Some(rect) = &mut self.draft.rect {
            rect.x = (f64::from(rect.x) + x - new_x).round() as i32;
            rect.y = (f64::from(rect.y) + y - new_y).round() as i32;
        }
    }

    fn place(&mut self, fit: Option<Fit>) {
        let picture = has_picture(&self.draft);
        let Some(r) = &mut self.draft.rect else {
            return;
        };
        let [w, h] = self.parent;
        let t = &mut self.draft.style.transform;
        if let Some(mode) = fit {
            t.translate = [0.; 2];
            if mode == Fit::Contain {
                let c = self.draft.crop;
                let nw = self.natural[0]
                    .saturating_sub(c.left)
                    .saturating_sub(c.right)
                    .max(1);
                let nh = self.natural[1]
                    .saturating_sub(c.top)
                    .saturating_sub(c.bottom)
                    .max(1);
                let scale = (w as f64 / nw as f64).min(h as f64 / nh as f64);
                // An unbounded picture keeps its native rect: fitting it is
                // a uniform scale. A bounded one gets a fitted box instead.
                if self.draft.fit == Fit::None {
                    r.width = nw;
                    r.height = nh;
                    t.scale = scale as f32;
                } else {
                    r.width = (nw as f64 * scale).round().max(1.) as u32;
                    r.height = (nh as f64 * scale).round().max(1.) as u32;
                    t.scale = 1.;
                }
            } else {
                if picture {
                    self.draft.fit = Fit::Stretch;
                }
                r.width = w;
                r.height = h;
                t.scale = 1.;
            }
        }
        r.x = ((f64::from(w) - f64::from(r.width)) / 2. - f64::from(t.translate[0])).round() as i32;
        r.y =
            ((f64::from(h) - f64::from(r.height)) / 2. - f64::from(t.translate[1])).round() as i32;
    }
}

fn edit(s: &mut App, action: impl FnOnce(&mut Item)) {
    if let Some(item) = s.properties.item.as_mut().filter(|i| !i.locked) {
        action(item);
    }
}

fn number(
    s: &App,
    key: &'static str,
    label: &'static str,
    value: f64,
    min: f64,
    update: impl Fn(&mut Item, f64) + 'static,
) -> El {
    let shown = format!("{value:.4}");
    let shown = shown.trim_end_matches('0').trim_end_matches('.');
    input(s, key, label, shown, "0", move |s, text| {
        let v = text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= min && *n <= u32::MAX as f64)
            .ok_or_else(|| format!("{label}: enter a valid number."))?;
        if key == "opacity" && v > 100. {
            return Err("Opacity must be 0–100%.".into());
        }
        edit(s, |item| update(item, v));
        Ok(())
    })
}

fn pair(label: &str, a: (&str, El), b: (&str, El)) -> El {
    let cell = |(caption, control): (&str, El)| {
        row()
            .center_y()
            .gap(6.)
            .min_w(0.)
            .flex_basis(0.)
            .grow(1.)
            .child(kit::muted(caption))
            .child(control)
    };
    line(label, row().gap(14.).child(cell(a)).child(cell(b)))
}

fn picker<T>(
    s: &App,
    key: &str,
    label: &str,
    current: T,
    options: &[T],
    change: impl Fn(&mut Item, T) + 'static,
) -> El
where
    T: serde::Serialize + serde::de::DeserializeOwned + 'static,
{
    let options = options
        .iter()
        .map(|v| {
            let value = json!(v);
            let caption = schema::humanize(value.as_str().unwrap_or_default());
            (value, caption)
        })
        .collect();
    line(
        label,
        choice(s, key, label, &json!(current), options, move |s, v| {
            if let Ok(value) = serde_json::from_value(v) {
                edit(s, |i| change(i, value));
            }
        }),
    )
}

const ALIGNS: [Align; 9] = [
    Align::TopLeft,
    Align::Top,
    Align::TopRight,
    Align::Left,
    Align::Center,
    Align::Right,
    Align::BottomLeft,
    Align::Bottom,
    Align::BottomRight,
];

pub(super) fn editor(s: &App) -> El {
    let Some(item) = &s.properties.item else {
        return form().child(kit::muted("Select an item."));
    };
    let d = &item.draft;
    let t = &d.style.transform;
    let mut body = form().child(section(&format!(
        "{} · {}",
        item.name,
        s.session.canvas_label(item.canvas)
    )));
    if item.locked {
        return body.child(kit::muted(
            "Unlock this item or its group in Sources to edit the transform.",
        ));
    }
    if d.rect.is_some() {
        let [x, y, w, h] = item.geometry();
        body = body
            .child(line(
                "",
                row()
                    .gap(6.)
                    .child(kit::button("properties/item/fit", "Fit", |s| {
                        edit(s, |i| i.place(Some(Fit::Contain)))
                    }))
                    .child(kit::button("properties/item/stretch", "Stretch", |s| {
                        edit(s, |i| i.place(Some(Fit::Stretch)))
                    }))
                    .child(kit::button("properties/item/center", "Center", |s| {
                        edit(s, |i| i.place(None))
                    })),
            ))
            .child(picker(
                s,
                "anchor",
                "Position anchor",
                item.anchor,
                &ALIGNS,
                |i, v| i.anchor = v,
            ))
            .child(pair(
                "Position",
                (
                    "X",
                    number(s, "x", "Position X", x, i32::MIN as f64, |i, v| {
                        i.geometry_change(0, v)
                    }),
                ),
                (
                    "Y",
                    number(s, "y", "Position Y", y, i32::MIN as f64, |i, v| {
                        i.geometry_change(1, v)
                    }),
                ),
            ))
            .child(pair(
                "Size",
                (
                    "W",
                    number(s, "width", "Width", w, 1., |i, v| i.geometry_change(2, v)),
                ),
                (
                    "H",
                    number(s, "height", "Height", h, 1., |i, v| i.geometry_change(3, v)),
                ),
            ));
    } else {
        body = body.child(kit::muted("Layout controls this item’s position and size."));
    }
    body = body
        .child(pair(
            "Transform",
            (
                "Rotation (°)",
                number(
                    s,
                    "rotate",
                    "Rotation",
                    t.rotate.into(),
                    -360_000.,
                    |i, v| i.draft.style.transform.rotate = v as f32,
                ),
            ),
            (
                "Scale (%)",
                number(
                    s,
                    "scale",
                    "Scale",
                    f64::from(t.scale) * 100.,
                    0.0001,
                    |i, v| i.draft.style.transform.scale = (v / 100.) as f32,
                ),
            ),
        ))
        .child(line(
            "Flip",
            row()
                .gap(18.)
                .child(kit::toggle(
                    "properties/item/flip-x",
                    "Horizontal",
                    t.flip_horizontal,
                    |s| {
                        edit(s, |i| {
                            i.draft.style.transform.flip_horizontal ^= true;
                        })
                    },
                ))
                .child(kit::toggle(
                    "properties/item/flip-y",
                    "Vertical",
                    t.flip_vertical,
                    |s| {
                        edit(s, |i| {
                            i.draft.style.transform.flip_vertical ^= true;
                        })
                    },
                )),
        ));
    if has_picture(d) {
        let fit = if d.fit.is_legacy() {
            Fit::Stretch
        } else {
            d.fit
        };
        body = body
            .child(picker(
                s,
                "bounds",
                "Bounding box",
                fit,
                &[
                    Fit::Stretch,
                    Fit::Contain,
                    Fit::Cover,
                    Fit::Width,
                    Fit::Height,
                    Fit::ScaleDown,
                    Fit::None,
                ],
                |i, v| i.draft.fit = v,
            ))
            .child(picker(s, "align", "Alignment", d.align, &ALIGNS, |i, v| {
                i.draft.align = v
            }));
        let c = d.crop;
        body = body
            .child(section("Crop"))
            .child(pair(
                "Horizontal",
                (
                    "Left",
                    number(s, "crop-left", "Crop left", c.left.into(), 0., |i, v| {
                        i.draft.crop.left = v.round() as u32
                    }),
                ),
                (
                    "Right",
                    number(s, "crop-right", "Crop right", c.right.into(), 0., |i, v| {
                        i.draft.crop.right = v.round() as u32
                    }),
                ),
            ))
            .child(pair(
                "Vertical",
                (
                    "Top",
                    number(s, "crop-top", "Crop top", c.top.into(), 0., |i, v| {
                        i.draft.crop.top = v.round() as u32
                    }),
                ),
                (
                    "Bottom",
                    number(
                        s,
                        "crop-bottom",
                        "Crop bottom",
                        c.bottom.into(),
                        0.,
                        |i, v| i.draft.crop.bottom = v.round() as u32,
                    ),
                ),
            ));
    }
    appearance(s, body, d)
}

fn appearance(s: &App, mut body: El, d: &SceneItem) -> El {
    use isocast_protocol::{Blend, ScaleFilter};
    let style = &d.style;
    body = body
        .child(section("Appearance"))
        .child(pair(
            "Appearance",
            (
                "Opacity (%)",
                number(
                    s,
                    "opacity",
                    "Opacity",
                    f64::from(style.opacity) * 100.,
                    0.,
                    |i, v| i.draft.style.opacity = (v / 100.) as f32,
                ),
            ),
            (
                "Radius",
                number(
                    s,
                    "radius",
                    "Corner radius",
                    style.radius.corners()[0].into(),
                    0.,
                    |i, v| i.draft.style.radius = Radius::All(v as f32),
                ),
            ),
        ))
        .child(picker(
            s,
            "blend",
            "Blending mode",
            d.blend,
            &[
                Blend::Normal,
                Blend::Additive,
                Blend::Subtract,
                Blend::Screen,
                Blend::Multiply,
                Blend::Lighten,
                Blend::Darken,
            ],
            |i, v| i.draft.blend = v,
        ));
    if has_picture(d) {
        body = body.child(picker(
            s,
            "sampling",
            "Scale filtering",
            d.scale_filter,
            &[
                ScaleFilter::Point,
                ScaleFilter::Bilinear,
                ScaleFilter::Bicubic,
                ScaleFilter::Lanczos,
                ScaleFilter::Area,
            ],
            |i, v| i.draft.scale_filter = v,
        ));
    }
    body = body.child(line(
        "",
        kit::toggle(
            "properties/item/border",
            "Border",
            style.border.is_some(),
            |s| {
                s.properties.discard_inputs("properties/item/border-");
                edit(s, |i| {
                    let border = &mut i.draft.style.border;
                    *border = border.is_none().then(|| Border {
                        width: 4.,
                        color: Color("#eeeae2".into()),
                    });
                });
            },
        ),
    ));
    if let Some(b) = &style.border {
        body = body
            .child(line(
                "Border width",
                row().child(number(
                    s,
                    "border-width",
                    "Border width",
                    b.width.into(),
                    0.,
                    |i, v| {
                        if let Some(b) = &mut i.draft.style.border {
                            b.width = v as f32;
                        }
                    },
                )),
            ))
            .child(line(
                "Border color",
                fields::color(
                    s,
                    "border-color",
                    "Border color",
                    &b.color.0,
                    false,
                    |s, v| {
                        edit(s, |i| {
                            if let Some(b) = &mut i.draft.style.border {
                                b.color = Color(fields::text(&v));
                            }
                        });
                    },
                ),
            ));
    }
    body = body.child(line(
        "",
        kit::toggle(
            "properties/item/shadow",
            "Shadow",
            style.shadow.is_some(),
            |s| {
                s.properties.discard_inputs("properties/item/shadow-");
                edit(s, |i| {
                    let shadow = &mut i.draft.style.shadow;
                    *shadow = shadow.is_none().then(|| Shadow {
                        x: 0.,
                        y: 8.,
                        blur: 24.,
                        color: Color("#00000099".into()),
                    });
                });
            },
        ),
    ));
    if let Some(shadow) = &style.shadow {
        body = body
            .child(pair(
                "Offset",
                (
                    "X",
                    number(
                        s,
                        "shadow-x",
                        "Shadow X",
                        shadow.x.into(),
                        i32::MIN as f64,
                        |i, v| {
                            if let Some(sh) = &mut i.draft.style.shadow {
                                sh.x = v as f32;
                            }
                        },
                    ),
                ),
                (
                    "Y",
                    number(
                        s,
                        "shadow-y",
                        "Shadow Y",
                        shadow.y.into(),
                        i32::MIN as f64,
                        |i, v| {
                            if let Some(sh) = &mut i.draft.style.shadow {
                                sh.y = v as f32;
                            }
                        },
                    ),
                ),
            ))
            .child(line(
                "Blur",
                row().child(number(
                    s,
                    "shadow-blur",
                    "Shadow blur",
                    shadow.blur.into(),
                    0.,
                    |i, v| {
                        if let Some(sh) = &mut i.draft.style.shadow {
                            sh.blur = v as f32;
                        }
                    },
                )),
            ))
            .child(line(
                "Shadow color",
                fields::color(
                    s,
                    "shadow-color",
                    "Shadow color",
                    &shadow.color.0,
                    false,
                    |s, v| {
                        edit(s, |i| {
                            if let Some(sh) = &mut i.draft.style.shadow {
                                sh.color = Color(fields::text(&v));
                            }
                        });
                    },
                ),
            ));
    }
    body.child(line(
        "Background",
        fields::color(
            s,
            "background",
            "Background",
            style.background.as_ref().map_or("", |c| c.0.as_str()),
            true,
            |s, v| {
                edit(s, |i| {
                    i.draft.style.background = v.as_str().map(|v| Color(v.to_owned()))
                });
            },
        ),
    ))
}
