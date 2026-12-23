use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;
use isocast_protocol::api::ImportObsParams;
use isocast_protocol::counted;
use isocast_protocol::library::{LibraryChange, LibraryImportObsParams};
use isocast_protocol::obs::{Discovery, FoundCollection, FoundProfile, Imported, Unsupported};
use isocast_protocol::optimize::ObsDiscoverParams;
use rune::FileDialogOptions;

use super::{
    App, El, Method, Page, Setup, Tx, available, background, call, col, current, el, engine,
    first_run, go, heading, install, kit, note, optimize, row,
};

#[derive(Default)]
pub(super) struct State {
    found: Option<Discovery>,
    selected: BTreeSet<usize>,
    completed: BTreeSet<usize>,
    move_key: bool,
}

pub(super) fn open(s: &mut App) {
    if !first_run(s) {
        return;
    }
    go(s, Page::Import);
    // Only look in OBS's settings folder after the person chooses Import.
    let discover = Method::ObsDiscover(Some(ObsDiscoverParams::default()));
    call(
        s,
        "Looking for OBS collections…",
        discover,
        |s, found: Discovery| {
            let mut state = State::default();
            if !found.collections.is_empty() {
                // The current collection comes first.
                state.selected.insert(0);
            }
            state.found = Some(found);
            s.wizard.import = state;
        },
    );
}

fn profile<'a>(found: &'a Discovery, c: &FoundCollection) -> Option<&'a FoundProfile> {
    let path = c.profile.as_ref()?;
    found.profiles.iter().find(|p| &p.path == path)
}

fn has_key(found: &Discovery, c: &FoundCollection) -> bool {
    engine::is_local()
        && profile(found, c)
            .and_then(|p| p.stream.as_ref())
            .is_some_and(|stream| stream.key_in_file && stream.service.is_some())
}

fn record_notes(s: &mut App, unsupported: Vec<Unsupported>, notes: Vec<String>) {
    s.wizard.notes.extend(
        unsupported
            .into_iter()
            .map(|u| format!("{}: {}", u.obs, u.reason)),
    );
    s.wizard.notes.extend(notes);
}

fn finished(s: &mut App) {
    s.reload();
    s.refresh_status();
    optimize::open(s);
}

fn complete(s: &mut App, index: usize) {
    let state = &mut s.wizard.import;
    state.completed.insert(index);
    state.selected.remove(&index);
    next(s);
}

// Import one job at a time. Keep completed rows on a partial failure so
// retrying the remaining selection won't import the earlier rows twice.
fn next(s: &mut App) {
    let first = s.wizard.import.completed.is_empty();
    if first && !first_run(s) {
        return;
    }
    let state = &s.wizard.import;
    let Some(index) = state.selected.first().copied() else {
        if !first {
            finished(s);
        }
        return;
    };
    let Some(found) = &state.found else { return };
    let Some(c) = found.collections.get(index) else {
        return;
    };
    let file = c.file.clone();
    if first && c.profile.is_none() {
        // A library switch needs both halves when no profile is in use.
        // ImportObs supplies a complete starter setup even without a profile.
        import_one(s, file, move |s| complete(s, index));
        return;
    }
    let job = LibraryImportObsParams {
        collection: Some(file),
        profile: c.profile.clone(),
        switch: first,
        stream_key: state.move_key && has_key(found, c),
        ..Default::default()
    };
    call(
        s,
        "Importing OBS collections…",
        Method::LibraryImportObs(Box::new(job)),
        move |s, change: LibraryChange| {
            record_notes(s, change.unsupported, change.notes);
            s.wizard.notes.extend(
                change
                    .problems
                    .into_iter()
                    .map(|p| format!("{}: {}", p.path, p.message)),
            );
            complete(s, index);
        },
    );
}

fn import_one(s: &mut App, collection: String, done: impl FnOnce(&mut App) + 'static) {
    let params = ImportObsParams {
        collection,
        profile: None,
        width: None,
        height: None,
        fps: None,
    };
    call(
        s,
        "Reading OBS collection…",
        Method::ImportObs(Box::new(params)),
        move |s, data: Imported| {
            if let Some(issue) = data.problems.first() {
                s.wizard.error = format!("{}: {}", issue.path, issue.message);
                return;
            }
            record_notes(s, data.unsupported, data.notes);
            install(s, data.setup, done);
        },
    );
}

fn read_setup(path: &Path) -> anyhow::Result<Setup> {
    let text = std::fs::read_to_string(path).context("Couldn’t open the setup file")?;
    let json = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    let mut setup = if json {
        Setup::from_json(&text)
    } else {
        Setup::from_toml(&text)
    }
    .context("Couldn’t read the setup")?;
    if let Some(folder) = path.parent() {
        setup.resolve_paths(folder);
    }
    Ok(setup)
}

pub(super) fn file_button(obs: bool) -> El {
    let (key, title, extensions): (_, _, &[&str]) = if obs {
        ("wizard/obs-file", "Choose OBS File…", &["json"])
    } else {
        ("wizard/open-file", "Open Setup…", &["toml", "json"])
    };
    kit::button(key, title, |_| {}).on_press(move |s: &mut App, tx: &mut Tx| {
        if !engine::is_local() || !first_run(s) {
            return;
        }
        let run = s.wizard.run;
        let page = s.wizard.page;
        let filter = if obs {
            "OBS scene collection"
        } else {
            "Isocast setup"
        };
        let options = FileDialogOptions {
            title: filter.into(),
            ..Default::default()
        }
        .filter(filter, extensions);
        tx.open_file(options, move |s: &mut App, result, _| {
            if !current(s, run) || s.wizard.page != page {
                return;
            }
            match result {
                Ok(Some(path)) if obs => {
                    import_one(s, path.to_string_lossy().into_owned(), optimize::open)
                }
                Ok(Some(path)) => background(
                    s,
                    "Reading setup…",
                    move || read_setup(&path),
                    |s, setup| {
                        install(s, setup, App::close_dialog);
                    },
                ),
                Ok(None) => {}
                Err(e) => s.wizard.error = e.to_string(),
            }
        });
    })
}

pub(super) fn view(s: &App) -> (El, El) {
    let state = &s.wizard.import;
    let started = !state.completed.is_empty();
    let mut body = col().gap(10.).child(heading("Choose scene collections"));
    if let Some(found) = &state.found {
        if found.collections.is_empty() {
            body = body.child(note(if found.found {
                "OBS has no scene collections to import."
            } else {
                "No OBS settings folder found on the recording computer."
            }));
        } else {
            body = body.child(note(if started {
                "Imported collections are in the library. Continue to use the first one."
            } else {
                "The first selected collection opens in Isocast. The others go into the library."
            }));
        }
        let mut can_move_key = false;
        for (index, c) in found.collections.iter().enumerate() {
            let completed = state.completed.contains(&index);
            let selected = state.selected.contains(&index);
            can_move_key |= selected && has_key(found, c);
            let toggle = kit::toggle(
                format!("wizard/obs/{index}"),
                &c.name,
                completed || selected,
                move |s| {
                    let state = &mut s.wizard.import;
                    if !state.selected.remove(&index) {
                        state.selected.insert(index);
                    }
                    // Consent only covers the profiles that were selected then.
                    state.move_key = false;
                },
            );
            let mut meta = format!(
                "{} · {}",
                counted(c.scenes, "scene"),
                counted(c.sources, "source")
            );
            if c.current {
                meta.push_str(" · Current in OBS");
            }
            if completed {
                meta.push_str(" · Imported");
            }
            let mut line = col()
                .gap(3.)
                .px(10.)
                .py(8.)
                .fill(kit::inset())
                .child(available(toggle, !completed))
                .child(note(meta).pl(24.));
            if let Some(p) = profile(found, c) {
                line = line.child(note(format!("{} · {}", p.name, p.summary)).pl(24.));
            }
            body = body.child(line);
        }
        if can_move_key {
            body = body.child(kit::toggle(
                "wizard/move-key",
                format!(
                    "Move selected stream keys to the {}",
                    engine::words().credential_store
                ),
                state.move_key,
                |s| s.wizard.import.move_key ^= true,
            ));
        }
        body = body.children(found.errors.iter().map(|e| note(&e.message)));
    }
    let mut footer = row().w_full().center_y().gap(8.);
    if started {
        footer = footer.child(kit::button("wizard/obs-finish", "Continue", finished));
    } else {
        footer = footer
            .child(kit::button("wizard/obs-back", "Back", |s| {
                go(s, Page::Welcome)
            }))
            .child(kit::quiet("wizard/obs-reload", "Refresh", open));
        if engine::is_local() {
            footer = footer.child(file_button(true));
        }
    }
    let import = kit::primary("wizard/import", "Import", next);
    (
        body,
        footer
            .child(el().grow(1.))
            .child(available(import, !state.selected.is_empty())),
    )
}
