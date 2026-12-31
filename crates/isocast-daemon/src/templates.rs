//! Templates (`template_list`, `template_apply`): `isocast_protocol::template`
//! makes the scenes and sources; this gives it the machine's devices and puts
//! the result in the library, as a new scene collection (an import like any
//! other), or in the live setup, through `apply`.

use isocast_protocol::Setup;
use isocast_protocol::api::{ApplyParams, RpcError};
use isocast_protocol::change::Change;
use isocast_protocol::library::{Collection, LibraryImportParams, Profile};
use isocast_protocol::template::{
    self, Canvases, TemplateApplied, TemplateApplyParams, TemplateTarget,
};

use crate::{Daemon, devices, expand_home, failed};

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

impl Daemon {
    pub(crate) fn template_apply(
        &self,
        params: TemplateApplyParams,
    ) -> Result<TemplateApplied, RpcError> {
        let TemplateApplyParams {
            template,
            options,
            target,
            name,
            switch,
            dry_run,
        } = params;
        let (revision, live, in_use) = {
            let state = self.state.read();
            (
                state.revision,
                state.setup.clone(),
                state.file.current().is_some(),
            )
        };
        let mut canvases = live.as_ref().map(Canvases::of).unwrap_or(Canvases {
            width: 1920,
            height: 1080,
            others: Vec::new(),
        });
        if target == TemplateTarget::Merge {
            if live.is_none() {
                return Err(RpcError {
                    code: RpcError::WRONG_STATE,
                    message: "target: there is no setup to merge into yet; leave it out to make a \
                              new collection"
                        .into(),
                });
            }
            for (field, given) in [
                ("name", name.is_some()),
                ("switch", switch.is_some()),
                ("options.width", options.width.is_some()),
                ("options.height", options.height.is_some()),
            ] {
                if given {
                    return Err(invalid(format!(
                        "{field}: only for a new collection; `merge` adds to the current one as \
                         it is"
                    )));
                }
            }
        }
        match (options.width, options.height) {
            (None, None) => {}
            (Some(width), Some(height))
                if [width, height]
                    .iter()
                    .all(|side| (16..=8192).contains(side) && side.is_multiple_of(2)) =>
            {
                (canvases.width, canvases.height) = (width, height);
            }
            (Some(_), Some(_)) => {
                return Err(invalid(
                    "options.width: width and height must be even numbers from 16 to 8192",
                ));
            }
            _ => return Err(invalid("options.width: give the width and height together")),
        }
        // A path given by a plugin, MCP client or another computer is checked
        // against the folders it may use when the setup is applied, not here.
        if crate::callers::is_local_unrestricted()
            && let Some(music) = options.music.as_deref().map(str::trim)
            && !music.is_empty()
            && !expand_home(music).is_file()
        {
            return Err(invalid(format!(
                "options.music: there is no file {music:?}"
            )));
        }
        let devices = devices().map_err(failed)?;
        let made = template::build(&devices, &options, &canvases).map_err(invalid)?;
        let mut result = TemplateApplied {
            template,
            target,
            applied: false,
            canvas: isocast_protocol::library::CollectionCanvas {
                width: canvases.width,
                height: canvases.height,
            },
            scenes: made.scene_list(),
            sources: made.source_list(),
            missing: made.missing.clone(),
            renamed: Vec::new(),
            notes: made.notes.clone(),
            problems: Vec::new(),
            collection: None,
            revision: None,
            setup: None,
        };
        let no_stream = live.as_ref().is_none_or(|setup| setup.stream.is_none());
        let no_stream_note = "Nowhere to stream to yet: a local person can add a destination \
                              with `isocast stream destination add twitch`, then set its key \
                              with `isocast stream key set`.";
        match (target, live) {
            (TemplateTarget::Merge, Some(live)) => {
                let merged = template::merge(&live, made, &devices);
                result.scenes = merged.scenes;
                result.sources = merged.sources;
                result.renamed = merged.renamed;
                // `merge` carries forward `made.notes` with the scoped-audio
                // note recomputed from each source's final `follow_scene`.
                result.notes = merged.notes;
                if no_stream {
                    result.notes.push(no_stream_note.into());
                }
                result.problems = merged.setup.validate();
                if dry_run {
                    result.setup = Some(merged.setup);
                    return Ok(result);
                }
                let applied = self.apply(ApplyParams {
                    message: Some("Added the stream-starter template".into()),
                    by: None,
                    revision,
                    change: Change::Setup(Box::new(merged.setup)),
                    live: false,
                })?;
                result.applied = true;
                result.revision = Some(applied.revision);
                result.notes.extend(applied.notes);
            }
            (_, live) => {
                if no_stream {
                    result.notes.push(no_stream_note.into());
                }
                let name = match name {
                    Some(name) => crate::library::check_name("name", &name)?,
                    None => "Stream".into(),
                };
                let collection = made.into_collection(&name, &canvases, live.as_ref());
                self.template_collection(
                    collection,
                    live,
                    // With nothing in use there is nothing to leave alone.
                    switch.unwrap_or(!in_use),
                    in_use,
                    dry_run,
                    &mut result,
                )?;
            }
        }
        Ok(result)
    }

    /// Put a template's `collection` in the library, and switch to it if
    /// asked; for a dry run, only say what setup it would be.
    fn template_collection(
        &self,
        collection: Collection,
        live: Option<Setup>,
        switch: bool,
        in_use: bool,
        dry_run: bool,
        result: &mut TemplateApplied,
    ) -> Result<(), RpcError> {
        let starter = || {
            let mut profile = Profile::starter("Default");
            if let Some(machine) = crate::this_machine() {
                profile.canvas.fps = isocast_protocol::init::starting_fps(machine);
            }
            profile
        };
        if dry_run {
            let profile = match live {
                Some(live) => live.into_parts("").1,
                None => starter(),
            };
            let setup = Setup::from_parts(collection, profile);
            result.problems = setup.validate();
            result.setup = Some(setup);
            return Ok(());
        }
        let change = self.library_import(LibraryImportParams {
            setup: None,
            collection: Some(collection),
            // The first collection needs a profile beside it.
            profile: (!in_use).then(starter),
            name: None,
            switch,
        })?;
        result.applied = true;
        result.problems = change.problems;
        result.revision = change.revision;
        result.notes.extend(change.notes);
        if let Some(entry) = change.collection {
            if !switch {
                result.notes.push(format!(
                    "The current collection is unchanged. Use the new one with `isocast \
                     collection switch {}` (method `library_switch`).",
                    entry.id
                ));
            }
            result.collection = Some(entry.id);
        }
        Ok(())
    }
}
