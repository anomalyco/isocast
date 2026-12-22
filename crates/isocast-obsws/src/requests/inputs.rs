//! Structural input edits and native properties for obs-websocket.

use isocast_protocol::{CanvasId, SceneLayout, SourceKind, devices::Devices, library::slug};

use super::{
    Answer, ApplyParams, Change, Ctx, Data, Fail, Filter, Map, Method, SceneItem, Source, Value,
    World, code, filter_defaults, filter_source, find_filter, input, json, no_setup, scene, uuid,
    world,
};

// Keyed merge patches update filters in place, and can replace anonymous
// scene items. Edit the snapshot instead, publishing all edits or none at
// exactly the revision we resolved the names and indices against.
pub(super) fn edit(ctx: &Ctx, make: impl FnOnce(&mut World) -> Answer) -> Answer {
    let mut world = World::new(ctx.live()?, None);
    if world.setup.is_none() {
        return Err(no_setup());
    }
    let response = make(&mut world)?;
    ctx.act(Method::Apply(Box::new(ApplyParams {
        message: None,
        by: None,
        revision: world.revision,
        change: Change::Setup(Box::new(world.setup.ok_or_else(no_setup)?)),
        live: false,
    })))?;
    Ok(response)
}

pub(super) fn canvas(world: &World, data: &Data) -> Result<CanvasId, Fail> {
    let Some(id) = data.str("canvasUuid")? else {
        return Ok(CanvasId::Main);
    };
    world
        .setup
        .as_ref()
        .ok_or_else(no_setup)?
        .canvas_ids()
        .into_iter()
        .find(|canvas| canvas.as_str() == id)
        .ok_or_else(|| {
            Fail::new(
                code::RESOURCE_NOT_FOUND,
                format!("Unknown canvasUuid `{id}`."),
            )
        })
}

// Reverse the names returned by GetInputKindList. Screen and desktop
// audio capture each represent multiple native kinds; these are their
// modes without an application or window selector.
pub(super) fn source_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "screen_capture" => Some("display"),
        "sck_audio_capture" => Some("system_audio"),
        _ => SourceKind::NAMES.iter().copied().find(|name| {
            let versioned = world::kind_for(name);
            kind == versioned || kind == world::unversioned(versioned)
        }),
    }
}

fn native_kind(kind: &str) -> Result<&'static str, Fail> {
    source_kind(kind).ok_or_else(|| {
        Fail::new(
            605,
            format!("inputKind: unknown kind `{kind}`. See GetInputKindList."),
        )
    })
}

pub(super) fn defaults(kind: &str) -> Answer {
    let label = native_kind(kind)?;
    // Required selectors have no default. Seed only the fields the
    // deserializer requires, then omit them from the settings.
    let mut seed = json!({"kind":label});
    let required = match label {
        "media" | "slideshow" => Some(("files", json!([]))),
        "camera" => Some(("device", json!(""))),
        "image" => Some(("path", json!(""))),
        "color" => Some(("color", json!(""))),
        _ => None,
    };
    if let Some((field, value)) = &required {
        seed[*field] = value.clone();
    }
    let defaults: SourceKind = serde_json::from_value(seed).map_err(|e| {
        Fail::new(
            code::REQUEST_PROCESSING_FAILED,
            format!("Defaults for `{kind}`: {e}"),
        )
    })?;
    let mut value = serde_json::to_value(defaults)
        .map_err(|e| Fail::new(code::REQUEST_PROCESSING_FAILED, e.to_string()))?;
    if let Some(map) = value.as_object_mut() {
        map.remove("kind");
        if let Some((field, _)) = required {
            map.remove(field);
        }
    }
    Ok(value)
}

fn settings<'a>(data: &Data<'a>, key: &str) -> Result<Option<&'a Map<String, Value>>, Fail> {
    match data.get(key) {
        None => Ok(None),
        Some(Value::Object(settings)) => Ok(Some(settings)),
        Some(_) => Err(Fail::new(
            code::INVALID_REQUEST_FIELD_TYPE,
            format!("`{key}` must be an object."),
        )),
    }
}

pub(super) fn create(world: &mut World, data: &Data) -> Answer {
    let canvas = canvas(world, data)?;
    let target = scene(world, data)?;
    let name = data.need_str("inputName")?;
    let kind = data.need_str("inputKind")?;
    let enabled = data.bool("sceneItemEnabled")?.unwrap_or(true);
    if world.find_input(Some(name), None).is_some() || world.find_scene(Some(name), None).is_some()
    {
        return Err(Fail::new(
            601,
            format!("A source already exists by the name `{name}`."),
        ));
    }
    let empty = Map::new();
    let settings = settings(data, "inputSettings")?.unwrap_or(&empty);
    let label = match native_kind(kind)? {
        "display" if settings.get("title").is_some() => "window",
        "display" if settings.get("app").is_some() => "application",
        other => other,
    };
    // A recreated name must not make an old UUID valid again.
    let id = format!("{}-{}", slug(name, "input"), world.revision);
    let mut value = Value::Object(settings.clone());
    value["kind"] = json!(label);
    value["id"] = json!(id);
    value["name"] = json!(name);
    let source: Source = serde_json::from_value(value).map_err(|e| {
        Fail::new(
            code::INVALID_REQUEST_FIELD,
            format!("inputSettings for `{kind}`: {e}"),
        )
    })?;
    let fields = source.kind.fields();
    if let Some(key) = settings.keys().find(|k| !fields.contains(k)) {
        return Err(Fail::new(
            code::RESOURCE_NOT_CONFIGURABLE,
            format!(
                "inputSettings.{key}: settings for {label}: {}.",
                fields.join(", ")
            ),
        ));
    }
    if !source.kind.has_video() {
        return Err(Fail::new(
            code::RESOURCE_NOT_CONFIGURABLE,
            "Isocast routes audio-only inputs through the mixer; they cannot be scene items.",
        ));
    }
    let scene_id = target.id.clone();
    let setup = world.setup.as_ref().ok_or_else(no_setup)?;
    let size = setup.canvas_of(canvas).ok_or_else(|| {
        Fail::new(
            code::RESOURCE_NOT_FOUND,
            setup.unknown_canvas("canvasUuid", canvas),
        )
    })?;
    let item: SceneItem = serde_json::from_value(json!({
        "source": id, "visible":enabled, "fit":"none",
        "rect":{"x":0, "y":0, "width":size.width, "height":size.height}
    }))
    .map_err(|e| Fail::new(code::REQUEST_PROCESSING_FAILED, e.to_string()))?;
    let items = target
        .arrangement(canvas)
        .map_or(&target.items, |layout| &layout.items);
    let item_id = world::item_id(&scene_id, &item, items.len());
    if world.source(&id).is_some()
        || items
            .iter()
            .enumerate()
            .any(|(i, old)| world::item_id(&scene_id, old, i) == item_id)
    {
        return Err(Fail::new(
            601,
            "The input or scene item id is already in use.",
        ));
    }
    // An extra canvas may still share its scene with main. Start its
    // independent arrangement from the fitted picture it currently shows.
    let arrangement = if canvas.is_main() {
        None
    } else if let Some(existing) = target.arrangement(canvas) {
        Some(existing.clone())
    } else {
        let mut items = target.items.clone();
        isocast_protocol::fit_items(
            &mut items,
            (setup.canvas.width, setup.canvas.height),
            (size.width, size.height),
            &|id| world.scene(id).is_some_and(|s| s.letterboxed_on(canvas)),
        );
        Some(SceneLayout {
            layout: target.layout.clone(),
            items,
        })
    };
    let setup = world.setup.as_mut().ok_or_else(no_setup)?;
    let target = setup
        .scenes
        .iter_mut()
        .find(|s| s.id == scene_id)
        .ok_or_else(|| Fail::new(code::RESOURCE_NOT_FOUND, "The scene went away."))?;
    if let Some(mut layout) = arrangement {
        layout.items.push(item);
        target.set_arrangement(canvas, Some(layout));
    } else {
        target.items.push(item);
    }
    if source.kind.has_audio() {
        setup.recording.program.audio.push(id.clone());
    }
    setup.sources.push(source);
    Ok(json!({ "inputUuid":uuid("input",&id), "sceneItemId":item_id }))
}

pub(super) fn remove(world: &mut World, data: &Data) -> Answer {
    fn remove_items(items: &mut Vec<SceneItem>, id: &str) -> Result<(), Fail> {
        for item in items.iter_mut() {
            remove_items(&mut item.children, id)?;
            if item.source.as_deref() == Some(id) && !item.children.is_empty() {
                return Err(Fail::new(
                    code::INVALID_RESOURCE_STATE,
                    "Move the other items nested inside this input before removing it.",
                ));
            }
        }
        items.retain(|item| item.source.as_deref() != Some(id));
        Ok(())
    }

    let id = input(world, data)?.id.clone();
    let setup = world.setup.as_mut().ok_or_else(no_setup)?;
    for scene in &mut setup.scenes {
        remove_items(&mut scene.items, &id)?;
        for layout in scene.vertical.iter_mut().chain(scene.canvases.values_mut()) {
            remove_items(&mut layout.items, &id)?;
        }
    }
    setup.sources.retain(|s| s.id != id);
    setup.recording.program.audio.retain(|s| s != &id);
    let iso = &mut setup.recording.iso;
    iso.sources.retain(|s| s != &id);
    iso.source_audio.remove(&id);
    for list in iso.audio.iter_mut().chain(iso.source_audio.values_mut()) {
        list.retain(|s| s != &id);
    }
    Ok(Value::Null)
}

fn filter_id(key: &str, name: &str, kind: &str) -> Result<Option<String>, Fail> {
    // Without an id, the kind itself is the key (including e.g. `chroma_key`).
    if name == kind {
        Ok(None)
    } else if name
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        Ok(Some(name.into()))
    } else {
        Err(Fail::new(
            code::INVALID_REQUEST_FIELD,
            format!("{key}: Isocast filter ids use lowercase letters, digits and dashes."),
        ))
    }
}

pub(super) fn change_filter(world: &mut World, data: &Data, request: &str) -> Answer {
    let id = filter_source(world, data)?.id.clone();
    let name = data.need_str("filterName")?;
    let source = world
        .setup
        .as_mut()
        .ok_or_else(no_setup)?
        .sources
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| Fail::new(code::RESOURCE_NOT_FOUND, "The source went away."))?;
    let check_free = |key: &str| {
        if source.filters.iter().any(|f| f.key() == key) {
            Err(Fail::new(
                601,
                format!("A filter already exists by the name `{key}`."),
            ))
        } else {
            Ok(())
        }
    };
    if request == "CreateSourceFilter" {
        let kind = data.need_str("filterKind")?;
        filter_defaults(kind)?;
        check_free(name)?;
        let empty = Map::new();
        let settings = settings(data, "filterSettings")?.unwrap_or(&empty);
        let mut value = Value::Object(settings.clone());
        value["kind"] = json!(kind);
        let mut filter: Filter = serde_json::from_value(value).map_err(|e| {
            Fail::new(
                code::INVALID_REQUEST_FIELD,
                format!("filterSettings for `{kind}`: {e}"),
            )
        })?;
        if let Some(key) = settings.keys().find(|k| !filter.kind.fields().contains(k)) {
            return Err(Fail::new(
                code::INVALID_REQUEST_FIELD,
                format!(
                    "filterSettings.{key}: settings for {kind}: {}.",
                    filter.kind.fields().join(", ")
                ),
            ));
        }
        filter.id = filter_id("filterName", name, kind)?;
        source.filters.push(filter);
        return Ok(Value::Null);
    }
    let (from, filter) = find_filter(source, name)?;
    match request {
        "RemoveSourceFilter" => {
            source.filters.remove(from);
        }
        "SetSourceFilterName" => {
            let new = data.need_str("newFilterName")?;
            if new != name {
                check_free(new)?;
                let id = filter_id("newFilterName", new, filter.kind.label())?;
                source.filters[from].id = id;
            }
        }
        "SetSourceFilterIndex" => {
            let filters = &mut source.filters;
            let to = data.need_number("filterIndex", 0.0, (filters.len() - 1) as f64)?;
            if to.fract() != 0.0 {
                return Err(Fail::new(
                    code::INVALID_REQUEST_FIELD,
                    "filterIndex must be an integer.",
                ));
            }
            let filter = filters.remove(from);
            filters.insert(to as usize, filter);
        }
        _ => {
            return Err(Fail::new(
                code::UNKNOWN_REQUEST_TYPE,
                "Unknown filter edit.",
            ));
        }
    }
    Ok(Value::Null)
}

pub(super) fn properties(ctx: &Ctx, data: &Data) -> Answer {
    let world = World::new(ctx.live()?, None);
    let source = input(&world, data)?;
    let property = data.need_str("propertyName")?;
    let list = || ctx.call::<Devices>(Method::Devices);
    let item = |name: &str, value: &str, enabled: bool| {
        json!({
            "itemName":name, "itemValue":value, "itemEnabled":enabled
        })
    };
    let items: Vec<Value> = match (source.kind.label(), property) {
        ("display" | "application", "display") => list()?
            .displays
            .iter()
            .map(|d| item(&d.name, &d.id, true))
            .collect(),
        ("camera", "device") => list()?
            .cameras
            .iter()
            .map(|d| item(&d.name, &d.id, !d.suspended))
            .collect(),
        ("microphone", "device") => list()?
            .microphones
            .iter()
            .map(|d| item(&d.name, &d.id, true))
            .collect(),
        ("application_audio", "app") => list()?
            .audio_apps
            .iter()
            .map(|app| {
                let id = if app.id.is_empty() {
                    app.bundle_id.as_deref().unwrap_or(&app.name)
                } else {
                    &app.id
                };
                item(&app.name, id, true)
            })
            .collect(),
        ("window" | "application", "app") => list()?
            .windows
            .iter()
            .map(|w| w.app.as_str())
            .filter(|app| !app.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|app| item(app, app, true))
            .collect(),
        (kind, _) => {
            return Err(Fail::new(
                code::RESOURCE_NOT_CONFIGURABLE,
                format!(
                    "propertyName: `{property}` isn't a list property of a {kind} input in Isocast."
                ),
            ));
        }
    };
    Ok(json!({ "propertyItems":items }))
}
