//! obs-websocket's scenes and their back-to-front item lists.

use std::collections::HashSet;

use isocast_protocol::api::{GetParams, Resolved, ResolvedItem};
use isocast_protocol::library::slug;
use isocast_protocol::{
    Align, Blend, CanvasId, Fit, MAX_TRANSITION_MS, Rect, ScaleFilter, Setup, SourceKind,
    Transition, TransitionKind,
};

use super::{
    Answer, ApplyParams, Change, Ctx, Data, Fail, Live, Method, Scene, SceneItem, Status, Value,
    World, code, json, missing, no_setup, preset_name, scene, uuid, world,
};

pub(super) fn handle(ctx: &Ctx, kind: &str, d: &Data) -> Answer {
    let detailed = matches!(
        kind,
        "GetSceneItemList"
            | "GetGroupSceneItemList"
            | "GetSceneItemTransform"
            | "SetSceneItemTransform"
    );
    let canvas = canvas(d)?;
    let mut live: Live = ctx.call(Method::Get(detailed.then_some(GetParams {
        resolved: true,
        canvas,
    })))?;
    let resolved = live.resolved.take().filter(|r| r.revision == live.revision);
    let mut world = World::new(live, None);
    if !canvas.is_main() {
        // An inherited arrangement is a fitted *view* of the main scene.
        // Writing it back would silently detach it or edit the main canvas.
        if !world.setup.as_ref().is_some_and(|s| s.has_canvas(canvas)) {
            return Err(Fail::new(
                code::RESOURCE_NOT_FOUND,
                format!("No canvas `{canvas}`."),
            ));
        }
        if !kind.starts_with("Get") {
            return Err(unsupported("Scene edits require the main canvas."));
        }
        world.setup = world.setup.as_ref().and_then(|s| s.for_canvas(canvas));
    }
    let status = detailed.then(|| ctx.status()).transpose()?;
    let (reply, apply) = plan(&world, kind, d, resolved.as_ref(), status.as_ref())?;
    if let Some(params) = apply {
        // The daemon checks the complete setup, live constraints and the
        // network caller's access. Don't report a new id until it succeeds.
        ctx.act(Method::Apply(Box::new(params)))?;
    }
    Ok(reply)
}

pub(super) fn canvas(d: &Data) -> Result<CanvasId, Fail> {
    CanvasId::parse(d.str("canvasUuid")?.unwrap_or("main")).map_err(invalid)
}

pub(super) fn plan(
    world: &World,
    kind: &str,
    d: &Data,
    resolved: Option<&Resolved>,
    status: Option<&Status>,
) -> Result<(Value, Option<ApplyParams>), Fail> {
    let mut apply = None;
    let reply = match kind {
        "GetGroupList" => Ok(json!({
            "groups": groups(world).into_iter().map(|g| g.name).collect::<Vec<_>>(),
        })),
        "CreateScene"
        | "RemoveScene"
        | "SetSceneName"
        | "GetSceneSceneTransitionOverride"
        | "SetSceneSceneTransitionOverride" => scene_request(&mut apply, world, kind, d),
        _ => item_request(&mut apply, world, kind, d, resolved, status),
    }?;
    Ok((reply, apply))
}

// A keyed merge can't express a reorder. Plan the edit on a typed copy
// from the same revision as the lookup. Never replay an index (including
// each step down to a group) or re-resolve a label on a newer revision.
fn edit(
    apply: &mut Option<ApplyParams>,
    world: &World,
    change: impl FnOnce(&mut Setup) -> Answer,
) -> Answer {
    let old = world.setup.as_ref().ok_or_else(no_setup)?;
    let mut setup = old.clone();
    let reply = change(&mut setup)?;
    if setup.scenes != old.scenes {
        *apply = Some(ApplyParams {
            message: None,
            by: None,
            revision: world.revision,
            change: Change::Setup(Box::new(setup)),
            live: false,
        });
    }
    Ok(reply)
}

fn invalid(message: impl Into<String>) -> Fail {
    Fail::new(code::INVALID_REQUEST_FIELD, message)
}

fn unsupported(message: impl Into<String>) -> Fail {
    Fail::new(code::RESOURCE_NOT_CONFIGURABLE, message)
}

fn integer(d: &Data, key: &str, min: i64, max: i64) -> Result<i64, Fail> {
    let n = d.need_number(key, min as f64, max as f64)?;
    if n.fract() != 0.0 {
        return Err(invalid(format!("`{key}` must be a whole number.")));
    }
    Ok(n as i64)
}

fn check_name(world: &World, name: &str) -> Result<(), Fail> {
    if name.trim().is_empty() {
        return Err(Fail::new(
            code::REQUEST_FIELD_EMPTY,
            "Give a nonblank scene name.",
        ));
    }
    if world
        .scenes()
        .iter()
        .any(|s| world.scene_name(&s.id) == name)
        || world
            .sources()
            .iter()
            .any(|s| world.input_name(&s.id) == name)
        || groups(world).iter().any(|g| g.name == name)
    {
        return Err(Fail::new(
            601,
            format!("A source or scene named `{name}` already exists."),
        ));
    }
    Ok(())
}

// A legacy anonymous box has a positional OBS id. Don't make a remembered
// id silently address another item by shifting such a box in its list.
fn check_shift(items: &[SceneItem]) -> Result<(), Fail> {
    if items.iter().any(|i| i.key().is_none()) {
        return Err(unsupported(
            "Give anonymous items an id before changing their index.",
        ));
    }
    Ok(())
}

fn remove_scene(setup: &mut Setup, id: &str) -> Result<(), Fail> {
    fn prune(items: &mut Vec<SceneItem>, id: &str) -> Result<(), Fail> {
        if let Some(at) = items.iter().position(|i| i.scene.as_deref() == Some(id)) {
            check_shift(&items[at + 1..])?;
            items.retain(|i| i.scene.as_deref() != Some(id));
        }
        for item in items {
            prune(&mut item.children, id)?;
        }
        Ok(())
    }
    setup.scenes.retain(|s| s.id != id);
    for scene in &mut setup.scenes {
        prune(&mut scene.items, id)?;
        for layout in scene.vertical.iter_mut().chain(scene.canvases.values_mut()) {
            prune(&mut layout.items, id)?;
        }
    }
    Ok(())
}

fn scene_mut<'a>(setup: &'a mut Setup, id: &str) -> Result<&'a mut Scene, Fail> {
    setup
        .scenes
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| Fail::new(code::RESOURCE_NOT_FOUND, "The scene went away."))
}

fn scene_request(apply: &mut Option<ApplyParams>, world: &World, kind: &str, d: &Data) -> Answer {
    if kind == "CreateScene" {
        let name = d.need_str("sceneName")?;
        check_name(world, name)?;
        // Include the revision so removing and recreating a label doesn't
        // let a stale UUID address the new scene.
        let base = format!("{}-{}", slug(name, "scene"), world.revision);
        let mut id = base.clone();
        let mut n = 1_usize;
        while world.scene(&id).is_some() || world.source(&id).is_some() {
            n += 1;
            id = format!("{base}-{n}");
        }
        return edit(apply, world, |setup| {
            let reply = json!({"sceneUuid": uuid("scene", &id)});
            setup.scenes.push(Scene {
                id,
                filters: Vec::new(),
                name: Some(name.to_owned()),
                items: Vec::new(),
                layout: None,
                transition: None,
                transition_from: Default::default(),
                vertical: None,
                canvases: Default::default(),
            });
            Ok(reply)
        });
    }
    let target = scene(world, d)?;
    if kind == "GetSceneSceneTransitionOverride" {
        let setup = world.setup.as_ref().ok_or_else(no_setup)?;
        return Ok(json!({
            "transitionName": target.transition.as_ref().map(|t| preset_name(setup, t)),
            "transitionDuration": target.transition.as_ref().filter(|t| !fixed(t)).map(|t| t.duration_ms),
        }));
    }
    edit(apply, world, |setup| {
        match kind {
            "RemoveScene" => {
                if setup.scenes.len() == 1 && setup.records_a_program() {
                    return Err(Fail::new(
                        603,
                        "The program recording needs at least one scene.",
                    ));
                }
                remove_scene(setup, &target.id)?;
            }
            "SetSceneName" => {
                let name = d.need_str("newSceneName")?;
                if world.scene_name(&target.id) != name {
                    check_name(world, name)?;
                    scene_mut(setup, &target.id)?.name = Some(name.into());
                }
            }
            "SetSceneSceneTransitionOverride" => {
                let next = scene_transition(target.transition.as_ref(), setup, d)?;
                scene_mut(setup, &target.id)?.transition = next;
            }
            _ => return Err(Fail::new(code::UNKNOWN_REQUEST_TYPE, kind)),
        }
        Ok(Value::Null)
    })
}

fn fixed(t: &Transition) -> bool {
    t.is_cut() || matches!(t.kind, TransitionKind::Stinger(_))
}

// Isocast stores a complete transition on a scene, not an independent
// duration slot. Resetting the duration uses the default transition's time.
fn scene_transition(
    old: Option<&Transition>,
    setup: &Setup,
    d: &Data,
) -> Result<Option<Transition>, Fail> {
    let default = &setup.transition;
    let duration = |t: &Transition| if fixed(t) { 300 } else { t.duration_ms };
    let name = d.str("transitionName")?;
    let mut next = match name {
        None if d.0.get("transitionName").is_some() => None,
        None => old.cloned(),
        Some(name) if old.is_some_and(|t| preset_name(setup, t) == name) => old.cloned(),
        Some(name) if setup.transition_presets.contains_key(name) => {
            setup.transition_presets.get(name).cloned()
        }
        Some(name) => {
            let ms = old.map_or_else(|| duration(default), duration);
            let kind = if name == "Cut" {
                TransitionKind::Cut
            } else if name == preset_name(setup, default) {
                default.kind.clone()
            } else {
                match name {
                    "Fade" => TransitionKind::Fade,
                    "Swipe" => TransitionKind::Swipe(isocast_protocol::Swipe {
                        swipe_in: true,
                        ..Default::default()
                    }),
                    "Slide" => TransitionKind::Slide(Default::default()),
                    "Fade to Color" => TransitionKind::FadeToColor(Default::default()),
                    "Luma Wipe" => TransitionKind::LumaWipe(Default::default()),
                    "Move" => TransitionKind::Move(Default::default()),
                    _ => {
                        return Err(Fail::new(
                            code::RESOURCE_NOT_FOUND,
                            format!("No transition named `{name}`."),
                        ));
                    }
                }
            };
            Some(Transition {
                kind,
                duration_ms: ms,
                ..Default::default()
            })
        }
    };
    if d.get("transitionDuration").is_some() {
        let ms = integer(d, "transitionDuration", 50, i64::from(MAX_TRANSITION_MS))?;
        let t = next.as_mut().filter(|t| !fixed(t)).ok_or_else(|| {
            unsupported(
                "`transitionDuration` needs a scene transition with a configurable duration.",
            )
        })?;
        t.duration_ms = ms as u32;
    } else if d.0.get("transitionDuration").is_some()
        && let Some(t) = next.as_mut().filter(|t| !fixed(t))
    {
        t.duration_ms = duration(default);
    }
    Ok(next)
}

// Groups are occurrences, not globally shared scenes. Keys are unique
// throughout a scene tree, but the same key can occur in another scene.
struct Group<'a> {
    scene: &'a Scene,
    item: &'a SceneItem,
    path: Vec<usize>,
    name: String,
    uuid: String,
}

fn groups(world: &World) -> Vec<Group<'_>> {
    fn walk<'a>(
        scene: &'a Scene,
        items: &'a [SceneItem],
        path: &mut Vec<usize>,
        used: &mut HashSet<String>,
        out: &mut Vec<Group<'a>>,
    ) {
        for (i, item) in items
            .iter()
            .enumerate()
            .filter(|(_, i)| !i.children.is_empty())
        {
            path.push(i);
            if item.source.is_none() && item.scene.is_none() {
                let base = item.id.as_deref().unwrap_or("group");
                let key = item.id.clone().unwrap_or_else(|| format!("#{path:?}"));
                let mut name = base.to_owned();
                let mut n = 1;
                while !used.insert(name.clone()) {
                    n += 1;
                    name = format!("{base} [{n}]");
                }
                out.push(Group {
                    scene,
                    item,
                    path: path.clone(),
                    name,
                    uuid: uuid("item", &format!("{}:{key}", scene.id)),
                });
            }
            walk(scene, &item.children, path, used, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    if world
        .scenes()
        .iter()
        .all(|s| s.items.iter().all(|i| i.children.is_empty()))
    {
        return out;
    }
    let mut used: HashSet<_> = world
        .scenes()
        .iter()
        .flat_map(|s| [s.id.clone(), world.scene_name(&s.id)])
        .chain(world.sources().iter().map(|s| world.input_name(&s.id)))
        .collect();
    for scene in world.scenes() {
        walk(scene, &scene.items, &mut Vec::new(), &mut used, &mut out);
    }
    out
}

fn new_item(world: &World, d: &Data) -> Result<SceneItem, Fail> {
    let name = d.str("sourceName")?;
    let id = d.str("sourceUuid")?;
    if name.is_none() && id.is_none() {
        return Err(missing("sourceName` or `sourceUuid"));
    }
    let (source, nested, audio_only) =
        match (world.find_input(name, id), world.find_scene(name, id)) {
            (Some(s), None) => (
                Some(s.id.clone()),
                None,
                s.kind.has_audio() && !s.kind.has_video(),
            ),
            (None, Some(s)) => (None, Some(s.id.clone()), false),
            (Some(_), Some(_)) => return Err(invalid("Ambiguous `sourceName`; use `sourceUuid`.")),
            _ => {
                return Err(Fail::new(
                    code::RESOURCE_NOT_FOUND,
                    "No such input or nested scene.",
                ));
            }
        };
    let canvas = &world.setup.as_ref().ok_or_else(no_setup)?.canvas;
    Ok(SceneItem {
        id: None,
        source,
        scene: nested,
        content: None,
        rect: (!audio_only).then_some(Rect {
            x: 0,
            y: 0,
            width: canvas.width,
            height: canvas.height,
        }),
        layout: None,
        crop: Default::default(),
        fit: if audio_only { Fit::Legacy } else { Fit::None },
        align: Align::Center,
        scale_filter: ScaleFilter::Bilinear,
        blend: Blend::Normal,
        visible: d.bool("sceneItemEnabled")?.unwrap_or(true),
        locked: false,
        show_transition: None,
        hide_transition: None,
        animations: Vec::new(),
        animate_changes: None,
        enter: None,
        exit: None,
        temporal: None,
        style: Default::default(),
        children: Vec::new(),
    })
}

// Duplicate the occurrence (including its children), never the shared
// sources. Allocate keys against the whole destination tree, not just the
// top-level items; also avoid collisions in the smaller OBS id space.
fn append(setup: &mut Setup, scene_id: &str, mut item: SceneItem, revision: u64) -> Answer {
    fn visit(items: &[SceneItem], f: &mut impl FnMut(usize, &SceneItem)) {
        for (i, item) in items.iter().enumerate() {
            f(i, item);
            visit(&item.children, f);
        }
    }
    fn rekey(item: &mut SceneItem, assign: &mut impl FnMut(&mut SceneItem)) {
        assign(item);
        for child in &mut item.children {
            rekey(child, assign);
        }
    }
    let scene = scene_mut(setup, scene_id)?;
    let mut keys = HashSet::new();
    let mut ids = HashSet::new();
    visit(&scene.items, &mut |i, item| {
        if let Some(key) = item.key() {
            keys.insert(key.to_owned());
        }
        ids.insert(world::item_id(&scene.id, item, i));
    });
    let mut n = 0_usize;
    rekey(&mut item, &mut |item| loop {
        n += 1;
        let key = format!("item-{revision}-{n}");
        if keys.insert(key.clone()) {
            item.id = Some(key);
            if ids.insert(world::item_id(&scene.id, item, 0)) {
                break;
            }
        }
    });
    let id = world::item_id(&scene.id, &item, scene.items.len());
    let nested = item.scene.is_some() || !item.children.is_empty();
    scene.items.push(item);
    // A copied group can introduce an indirect cycle, even through a
    // hidden child or an inherited layout. Use the setup's graph checks.
    if nested && let Some(issue) = setup.validate().first() {
        return Err(invalid(format!("{}: {}", issue.path, issue.message)));
    }
    Ok(json!({"sceneItemId": id}))
}

const BLENDS: &[(&str, Blend)] = &[
    ("OBS_BLEND_NORMAL", Blend::Normal),
    ("OBS_BLEND_ADDITIVE", Blend::Additive),
    ("OBS_BLEND_SUBTRACT", Blend::Subtract),
    ("OBS_BLEND_SCREEN", Blend::Screen),
    ("OBS_BLEND_MULTIPLY", Blend::Multiply),
    ("OBS_BLEND_LIGHTEN", Blend::Lighten),
    ("OBS_BLEND_DARKEN", Blend::Darken),
];

fn blend_mode(item: &SceneItem) -> &'static str {
    BLENDS
        .iter()
        .find(|(_, b)| *b == item.blend)
        .map_or("OBS_BLEND_NORMAL", |(s, _)| *s)
}

fn item_request(
    apply: &mut Option<ApplyParams>,
    world: &World,
    kind: &str,
    d: &Data,
    resolved: Option<&Resolved>,
    status: Option<&Status>,
) -> Answer {
    let name = d.str("sceneName")?;
    let id = d.str("sceneUuid")?;
    if name.is_none() && id.is_none() {
        return Err(missing("sceneName` or `sceneUuid"));
    }
    let groups = groups(world);
    let group = groups
        .iter()
        .find(|g| id.map_or_else(|| name == Some(g.name.as_str()), |id| id == g.uuid));
    let (parent, items, path) = if let Some(group) = group {
        if matches!(
            kind,
            "GetSceneItemList" | "CreateSceneItem" | "RemoveSceneItem" | "DuplicateSceneItem"
        ) {
            return Err(Fail::new(602, "This request needs a scene, not a group."));
        }
        (
            group.scene,
            group.item.children.as_slice(),
            group.path.as_slice(),
        )
    } else {
        let parent = scene(world, d)?;
        if kind == "GetGroupSceneItemList" {
            return Err(Fail::new(602, "This request needs a group, not a scene."));
        }
        (parent, parent.items.as_slice(), &[][..])
    };
    let as_group = |item: &SceneItem| groups.iter().find(|g| std::ptr::eq(g.item, item));
    let source_ref = |item: &SceneItem| {
        if let Some(g) = as_group(item) {
            (g.name.clone(), g.uuid.clone())
        } else {
            let (name, id, _, _) = world.item_source(item);
            (name, id)
        }
    };
    let mut boxes = resolved
        .and_then(|r| r.scenes.iter().find(|s| s.id == parent.id))
        .map_or(&[][..], |s| s.items.as_slice());
    for &i in path {
        boxes = boxes.get(i).map_or(&[][..], |b| b.children.as_slice());
    }
    let geometry = |i: usize, item: &SceneItem| Geometry::new(world, item, boxes.get(i), status);
    match kind {
        "GetSceneItemList" | "GetGroupSceneItemList" => {
            let mut list = if group.is_some() {
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| world.item_entry(parent, i, item))
                    .collect()
            } else {
                world.item_list(parent)
            };
            for (i, (entry, item)) in list.iter_mut().zip(items).enumerate() {
                if let Some(g) = as_group(item) {
                    entry["sourceName"] = json!(g.name);
                    entry["sourceUuid"] = json!(g.uuid);
                }
                entry["sceneItemBlendMode"] = json!(blend_mode(item));
                entry["sceneItemTransform"] = geometry(i, item).describe(item);
            }
            return Ok(json!({"sceneItems": list}));
        }
        "GetSceneItemId" => {
            let source = d.need_str("sourceName")?;
            let offset = if d.get("searchOffset").is_some() {
                integer(d, "searchOffset", -1, i32::MAX.into())?
            } else {
                0
            };
            let mut matches = items.iter().enumerate().filter(|(_, item)| {
                source_ref(item).0 == source
                    || item.source.as_deref() == Some(source)
                    || item.scene.as_deref() == Some(source)
                    || item.id.as_deref() == Some(source)
            });
            let (i, item) = if offset < 0 {
                matches.next_back()
            } else {
                matches.nth(offset as usize)
            }
            .ok_or_else(|| {
                Fail::new(
                    code::RESOURCE_NOT_FOUND,
                    format!("No item for `{source}` at searchOffset {offset}."),
                )
            })?;
            return Ok(json!({"sceneItemId": world::item_id(&parent.id, item, i)}));
        }
        "CreateSceneItem" => {
            let item = new_item(world, d)?;
            return edit(apply, world, |setup| {
                append(setup, &parent.id, item, world.revision)
            });
        }
        _ => {}
    }
    let id = integer(d, "sceneItemId", 0, i32::MAX.into())?;
    let (index, item) = if group.is_some() {
        items
            .iter()
            .enumerate()
            .find(|(i, item)| world::item_id(&parent.id, item, *i) == id)
    } else {
        world.find_item(parent, id)
    }
    .ok_or_else(|| {
        Fail::new(
            code::RESOURCE_NOT_FOUND,
            format!("No scene item with id `{id}` in this list."),
        )
    })?;
    if items
        .iter()
        .enumerate()
        .skip(index + 1)
        .any(|(i, other)| world::item_id(&parent.id, other, i) == id)
    {
        return Err(Fail::new(
            code::INVALID_RESOURCE_STATE,
            format!("More than one item has sceneItemId `{id}` in this list."),
        ));
    }
    match kind {
        "GetSceneItemSource" => {
            let (name, id) = source_ref(item);
            Ok(json!({"sourceName": name, "sourceUuid": id}))
        }
        "GetSceneItemEnabled" => Ok(json!({"sceneItemEnabled": item.visible})),
        "GetSceneItemLocked" => Ok(json!({"sceneItemLocked": item.locked})),
        "GetSceneItemIndex" => Ok(json!({"sceneItemIndex": index})),
        "GetSceneItemBlendMode" => Ok(json!({"sceneItemBlendMode": blend_mode(item)})),
        // The engine blends in encoded values, with no method switch.
        "GetSceneItemBlendMethod" => {
            Ok(json!({"sceneItemBlendMethod": "OBS_BLEND_METHOD_SRGB_OFF"}))
        }
        "GetSceneItemTransform" => {
            Ok(json!({"sceneItemTransform": geometry(index, item).describe(item)}))
        }
        "DuplicateSceneItem" => {
            let name = d.str("destinationSceneName")?;
            let id = d.str("destinationSceneUuid")?;
            let dest = if id.is_none() && name.is_none() {
                parent
            } else {
                world.find_scene(name, id).ok_or_else(|| {
                    Fail::new(code::RESOURCE_NOT_FOUND, "No such destination scene.")
                })?
            };
            edit(apply, world, |setup| {
                append(setup, &dest.id, item.clone(), world.revision)
            })
        }
        _ => edit(apply, world, |setup| {
            let mut list = &mut scene_mut(setup, &parent.id)?.items;
            for &i in path {
                list = &mut list[i].children;
            }
            match kind {
                "RemoveSceneItem" => {
                    check_shift(&list[index + 1..])?;
                    list.remove(index);
                }
                "SetSceneItemIndex" => {
                    let to = integer(d, "sceneItemIndex", 0, (list.len() - 1) as i64)? as usize;
                    if index == to {
                        return Ok(Value::Null);
                    }
                    check_shift(&list[index.min(to)..=index.max(to)])?;
                    let moved = list.remove(index);
                    list.insert(to, moved);
                }
                "SetSceneItemEnabled" => list[index].visible = d.need_bool("sceneItemEnabled")?,
                "SetSceneItemLocked" => list[index].locked = d.need_bool("sceneItemLocked")?,
                "SetSceneItemBlendMode" => {
                    let mode = d.need_str("sceneItemBlendMode")?;
                    list[index].blend = BLENDS
                        .iter()
                        .find(|(s, _)| *s == mode)
                        .map(|(_, b)| *b)
                        .ok_or_else(|| {
                            invalid(format!(
                                "Unknown `sceneItemBlendMode` `{mode}`. Valid: {}.",
                                BLENDS
                                    .iter()
                                    .map(|(s, _)| *s)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                        })?;
                }
                "SetSceneItemTransform" => geometry(index, item).update(&mut list[index], d)?,
                _ => return Err(Fail::new(code::UNKNOWN_REQUEST_TYPE, kind)),
            }
            Ok(Value::Null)
        }),
    }
}
const BOUNDS: &[(&str, Fit)] = &[
    ("OBS_BOUNDS_NONE", Fit::None),
    ("OBS_BOUNDS_STRETCH", Fit::Stretch),
    ("OBS_BOUNDS_SCALE_INNER", Fit::Contain),
    ("OBS_BOUNDS_SCALE_OUTER", Fit::Cover),
    ("OBS_BOUNDS_SCALE_TO_WIDTH", Fit::Width),
    ("OBS_BOUNDS_SCALE_TO_HEIGHT", Fit::Height),
    ("OBS_BOUNDS_MAX_ONLY", Fit::ScaleDown),
];

const ALIGNMENTS: &[(i64, Align)] = &[
    (0, Align::Center),
    (1, Align::Left),
    (2, Align::Right),
    (4, Align::Top),
    (5, Align::TopLeft),
    (6, Align::TopRight),
    (8, Align::Bottom),
    (9, Align::BottomLeft),
    (10, Align::BottomRight),
];

fn clips(fit: Fit) -> bool {
    matches!(fit, Fit::Cover | Fit::Width | Fit::Height)
}

// A live picture can have a different size from the source's settings.
// Captures without a picture yet have no known native size.
fn picture(world: &World, item: &SceneItem, status: Option<&Status>) -> Option<(u32, u32)> {
    let setup = world.setup.as_ref()?;
    let canvas = (setup.canvas.width, setup.canvas.height);
    if item.scene.is_some() {
        return Some(canvas);
    }
    let id = item.source.as_deref()?;
    if let Some(size) = status
        .and_then(|s| s.engine.as_ref())
        .and_then(|engine| engine.sources.iter().find(|s| s.source == id))
        .and_then(|s| s.width.zip(s.height))
        .filter(|&(w, h)| w != 0 && h != 0)
    {
        return Some(size);
    }
    match &world.source(id)?.kind {
        SourceKind::TestPattern(s) => Some((s.width, s.height)),
        SourceKind::Browser(s) => Some((s.width, s.height)),
        SourceKind::Chat(s) => Some((s.width, s.height)),
        SourceKind::Camera(s) => s.width.zip(s.height),
        SourceKind::Image(s) => s.width.zip(s.height),
        SourceKind::Slideshow(s) => s.width.zip(s.height),
        SourceKind::Text(s) => s.width.zip(s.height),
        SourceKind::Color(s) => Some(s.width.zip(s.height).unwrap_or(canvas)),
        _ => None,
    }
}

struct Geometry {
    origin: [f64; 2],
    size: [u32; 2],
    source: Option<(u32, u32)>,
}

fn scales(item: &SceneItem) -> [f32; 2] {
    let t = item.style.transform;
    [t.flip_horizontal, t.flip_vertical].map(|flip| if flip { -t.scale } else { t.scale })
}

impl Geometry {
    fn new(
        world: &World,
        item: &SceneItem,
        resolved: Option<&ResolvedItem>,
        status: Option<&Status>,
    ) -> Self {
        let (origin, size) = if let Some(r) = resolved.map(|r| r.rect) {
            ([r.x, r.y].map(f64::from), [r.width as u32, r.height as u32])
        } else if let Some(r) = item.rect {
            ([r.x, r.y].map(f64::from), [r.width, r.height])
        } else {
            ([0.; 2], [0; 2])
        };
        Self {
            origin,
            size,
            source: picture(world, item, status),
        }
    }

    // Isocast transforms around the centre. Express that exact transform
    // using the top-left anchor (alignment 5) in the parent's coordinates.
    fn position(&self, item: &SceneItem) -> [f64; 2] {
        let t = item.style.transform;
        let [sx, sy] = scales(item).map(f64::from);
        let (sin, cos) = f64::from(t.rotate).to_radians().sin_cos();
        let [w, h] = self.size.map(f64::from);
        [
            self.origin[0] + f64::from(t.translate[0]) + (w - w * sx * cos + h * sy * sin) / 2.,
            self.origin[1] + f64::from(t.translate[1]) + (h - w * sx * sin - h * sy * cos) / 2.,
        ]
    }

    fn describe(&self, item: &SceneItem) -> Value {
        let [x, y] = self.position(item);
        let [sx, sy] = scales(item);
        let [w, h] = self.size;
        let (sw, sh) = self.source.unwrap_or((w, h));
        let crop = item.crop;
        let bounds = BOUNDS
            .iter()
            .find(|(_, fit)| *fit == item.fit)
            .map_or("OBS_BOUNDS_STRETCH", |(name, _)| *name);
        let align = ALIGNMENTS
            .iter()
            .find(|(_, align)| *align == item.align)
            .map_or(0, |(n, _)| *n);
        json!({
            "positionX": x, "positionY": y, "rotation": item.style.transform.rotate,
            "scaleX": sx, "scaleY": sy,
            "width": f64::from(w) * f64::from(sx.abs()),
            "height": f64::from(h) * f64::from(sy.abs()),
            "sourceWidth": sw, "sourceHeight": sh,
            "alignment": 5, "boundsType": bounds, "boundsAlignment": align,
            "boundsWidth": w, "boundsHeight": h,
            "cropLeft": crop.left, "cropRight": crop.right,
            "cropTop": crop.top, "cropBottom": crop.bottom, "cropToBounds": clips(item.fit),
        })
    }

    fn update(mut self, item: &mut SceneItem, d: &Data) -> Result<(), Fail> {
        let raw = d
            .get("sceneItemTransform")
            .ok_or_else(|| missing("sceneItemTransform"))?;
        let fields = raw.as_object().ok_or_else(|| {
            Fail::new(
                code::INVALID_REQUEST_FIELD_TYPE,
                "`sceneItemTransform` must be an object.",
            )
        })?;
        let d = Data(raw);
        let before = self.describe(item);
        let mut position = self.position(item);
        let mut scale = scales(item);
        let old_crop = item.crop;
        let old_fit = item.fit;
        let mut resized = false;
        for (key, value) in fields {
            // Clients commonly send a complete Get response with just one
            // field changed. Keep read-only fields and legacy defaults intact.
            if before
                .get(key)
                .is_some_and(|v| v == value || (v.is_number() && v.as_f64() == value.as_f64()))
            {
                continue;
            }
            let number = || d.need_number(key, f64::from(i32::MIN), f64::from(i32::MAX));
            let pixels = || integer(&d, key, 0, i32::MAX.into()).map(|n| n as u32);
            match key.as_str() {
                "positionX" => position[0] = number()?,
                "positionY" => position[1] = number()?,
                "rotation" => item.style.transform.rotate = number()? as f32,
                "scaleX" => scale[0] = number()? as f32,
                "scaleY" => scale[1] = number()? as f32,
                "cropLeft" => item.crop.left = pixels()?,
                "cropRight" => item.crop.right = pixels()?,
                "cropTop" => item.crop.top = pixels()?,
                "cropBottom" => item.crop.bottom = pixels()?,
                "boundsWidth" | "boundsHeight" => {
                    let axis = usize::from(key == "boundsHeight");
                    self.size[axis] = integer(&d, key, 1, i32::MAX.into())? as u32;
                    resized = true;
                }
                "boundsType" => {
                    let name = d.need_str(key)?;
                    item.fit = BOUNDS
                        .iter()
                        .find(|(k, _)| *k == name)
                        .map(|(_, fit)| *fit)
                        .ok_or_else(|| invalid(format!("Unknown `boundsType` `{name}`.")))?;
                }
                "boundsAlignment" => {
                    let code = integer(&d, key, 0, 10)?;
                    item.align = ALIGNMENTS
                        .iter()
                        .find(|(n, _)| *n == code)
                        .map(|(_, a)| *a)
                        .ok_or_else(|| invalid("Invalid `boundsAlignment`."))?;
                }
                "cropToBounds" => {} // Checked against the final fit below.
                "alignment" => {
                    return Err(unsupported("Only top-left `alignment` (5) is supported."));
                }
                "sourceWidth" | "sourceHeight" | "width" | "height" => {
                    return Err(unsupported(format!(
                        "`{key}` is derived; set the bounds or scale instead."
                    )));
                }
                _ => return Err(invalid(format!("Unknown `sceneItemTransform.{key}`."))),
            }
        }
        if item.source.is_none()
            && item.scene.is_none()
            && item.content.is_none()
            && (!item.crop.is_none() || !item.fit.is_stretch() || !item.align.is_center())
        {
            return Err(unsupported(
                "Only a picture can be cropped, fitted or aligned.",
            ));
        }
        if fields.contains_key("cropToBounds") && d.need_bool("cropToBounds")? != clips(item.fit) {
            return Err(unsupported(
                "`cropToBounds` is fixed by the bounding box type.",
            ));
        }
        if scale[0] == 0. || scale[1] == 0. {
            return Err(invalid("Scale must be nonzero."));
        }
        if scale[0].abs() != scale[1].abs() {
            return Err(unsupported(
                "Set equal absolute `scaleX` and `scaleY`, or stretch to bounds.",
            ));
        }
        if resized && (item.rect.is_none() || item.fit == Fit::None) {
            return Err(unsupported(
                "Set bounds on a rect item with a bounding box type other than NONE.",
            ));
        }
        if old_crop != item.crop || old_fit != item.fit {
            let c = item.crop;
            if let Some((w, h)) = self.source {
                let left = c.left.saturating_add(c.right);
                let top = c.top.saturating_add(c.bottom);
                if left >= w || top >= h {
                    return Err(Fail::new(
                        code::REQUEST_FIELD_OUT_OF_RANGE,
                        "Crop would remove the whole picture.",
                    ));
                }
                if item.fit == Fit::None && item.rect.is_some() {
                    self.size = [w - left, h - top];
                    resized = true;
                }
            }
        }
        let t = &mut item.style.transform;
        t.flip_horizontal = scale[0] < 0.;
        t.flip_vertical = scale[1] < 0.;
        t.scale = scale[0].abs();
        let after = self.position(item);
        for axis in 0..2 {
            let delta = position[axis] - after[axis];
            if delta == 0. {
                continue;
            }
            let mut shift = f64::from(item.style.transform.translate[axis]) + delta;
            // Keep integer motion in the rect; the transform carries the
            // fractional part, or all of the offset on a CSS layout item.
            if let Some(r) = &mut item.rect {
                let coord = if axis == 0 { &mut r.x } else { &mut r.y };
                let moved = f64::from(*coord) + delta.round();
                if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&moved) {
                    return Err(Fail::new(
                        code::REQUEST_FIELD_OUT_OF_RANGE,
                        "Position exceeds the canvas coordinate range.",
                    ));
                }
                *coord = moved as i32;
                shift -= delta.round();
            }
            item.style.transform.translate[axis] = shift as f32;
        }
        if resized && let Some(r) = &mut item.rect {
            [r.width, r.height] = self.size;
        }
        Ok(())
    }
}
