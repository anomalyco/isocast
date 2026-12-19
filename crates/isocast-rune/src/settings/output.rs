//! Recording, per-source ISO routing and replay buffer.
use isocast_protocol::{Codec, Container, EncoderQuality, QualityPreset, Recording, replay};
use rune::{FileDialogOptions, Tx};

use super::{
    App, Draft, El, EngineOs, band, change, choices, col, current, edit, engine, group_with, hint,
    kit, model, number, row, setting, toggle, units,
};

pub(super) fn summary(s: &App, d: &Draft) -> El {
    let canvas = &d.setup.canvas;
    let rec = &d.setup.recording;
    let mut parts = vec![format!(
        "{}×{} · {} fps",
        canvas.width, canvas.height, canvas.fps
    )];
    if rec.program.enabled {
        let e = &rec.program.encoder;
        if let Some(option) = Codec::options().into_iter().find(|c| c.codec == e.codec) {
            let container = match e.container {
                Container::Mov => "MOV",
                Container::Mp4 => "MP4",
            };
            parts.push(format!("{} · {container}", option.label));
        }
        if !rec.program.audio.is_empty() {
            parts.push("Stereo 48 kHz".into());
        }
        parts.push(format!(
            "~{:.1} GB/h",
            rec.program.bytes_per_second(canvas) * 3600.0 / 1e9
        ));
    } else if rec.iso.enabled {
        parts.push(format!("{} ISO files", rec.iso.sources.len()));
    }
    if rec.folder == d.base.recording.folder
        && let Some(free) = s
            .session
            .status
            .as_ref()
            .and_then(|x| x.recording_free_bytes)
    {
        parts.push(model::gigabytes_free(free));
    }
    kit::muted(parts.join("   ·   ")).truncate()
}

fn browse(s: &mut App, tx: &mut Tx) {
    let generation = s.settings.generation;
    let options = FileDialogOptions {
        title: "Choose a recording folder".into(),
        ..Default::default()
    };
    tx.open_folder(options, move |s: &mut App, result, _| {
        if !current(s, generation) {
            return;
        }
        match result {
            Ok(Some(path)) => match path.into_os_string().into_string() {
                Ok(folder) => edit(s, |d| d.setup.recording.folder = folder),
                Err(_) => s.settings.error = "Choose a folder with a UTF-8 path.".into(),
            },
            Ok(None) => {}
            Err(err) => s.settings.error = err.to_string(),
        }
    });
}

fn revert(key: &'static str, reset: impl Fn(&mut Recording, &Recording) + 'static) -> El {
    let prefix = format!("{key}/");
    kit::quiet(format!("settings/revert/{key}"), "Revert", move |s| {
        edit(s, |d| {
            d.invalid.retain(|k, _| !k.starts_with(&prefix));
            reset(&mut d.setup.recording, &d.base.recording);
        })
    })
    .label(format!("Revert {key} settings"))
}

pub(super) fn view(d: &Draft) -> El {
    let rec = &d.setup.recording;
    let mut path = row().w_full().min_w(0.0).center_y().gap(6.0).child(
        kit::field(
            "settings/folder",
            &rec.folder,
            "Recording folder",
            |s, value| edit(s, |d| d.setup.recording.folder = value),
        )
        .label("Recording folder"),
    );
    if engine::is_local() {
        path = path.child(
            row()
                .key("settings/browse")
                .role("button")
                .label("Choose a recording folder")
                .focusable(true)
                .tab_always(true)
                .press_on_return()
                .focus_ring(1.0, -1.0, kit::accent())
                .center()
                .h(26.0)
                .px(10.0)
                .radius(5.0)
                .fill(kit::chrome())
                .hover_fill(kit::hover())
                .on_press(browse)
                .child(kit::label("Browse…")),
        );
    }
    let mut rows = vec![setting("Recording path", path)];
    let program = &rec.program;
    let iso = &rec.iso;
    let program_quality = program.enabled && variable(program.encoder.codec);
    let iso_quality = iso.enabled && variable(iso.encoder.codec);
    let pq = program.encoder.quality.value();
    let iq = iso.encoder.quality.value();
    if program_quality || iso_quality {
        let quality = if program_quality && iso_quality && pq != iq {
            None
        } else if program_quality {
            Some(pq)
        } else {
            Some(iq)
        };
        let presets = [
            (QualityPreset::Low, "Low"),
            (QualityPreset::Medium, "Medium"),
            (QualityPreset::High, "High"),
            (QualityPreset::VeryHigh, "Very High"),
            (QualityPreset::Incredible, "Incredible"),
        ];
        let selected = presets
            .iter()
            .find(|(q, _)| Some(EncoderQuality::Preset(*q).value()) == quality)
            .map(|(q, _)| *q);
        rows.push(setting(
            "Recording quality",
            choices("quality", selected, presets, |d, preset| {
                let q = EncoderQuality::Preset(preset);
                d.setup.recording.program.encoder.quality = q;
                let iso = &mut d.setup.recording.iso.encoder;
                iso.quality = q;
                // Incredible HEVC promotes an omitted depth to 10. Only the
                // Mac engine captures screens at that depth.
                if engine::os() != EngineOs::Macos && iso.bit_depth.is_none() && iso.depth() == 10 {
                    iso.bit_depth = Some(8);
                }
            }),
        ));
        if program_quality {
            rows.push(setting(
                "Program quality",
                number(
                    d,
                    "recording/program",
                    "Program quality",
                    pq,
                    1..=100,
                    |d, n| d.setup.recording.program.encoder.quality = EncoderQuality::Value(n),
                ),
            ));
        }
        if iso_quality {
            rows.push(setting(
                "ISO quality",
                number(d, "recording/iso", "ISO quality", iq, 1..=100, |d, n| {
                    d.setup.recording.iso.encoder.quality = EncoderQuality::Value(n)
                }),
            ));
        }
    }
    rows.push(setting(
        "Keep free",
        units(
            number(
                d,
                "recording/free",
                "Free space in GB",
                rec.keep_free_gb,
                0.0..=1_000_000.0,
                |d, n| d.setup.recording.keep_free_gb = n,
            ),
            "GB",
        ),
    ));
    let reset = revert("recording", |r, b| {
        r.folder.clone_from(&b.folder);
        r.keep_free_gb = b.keep_free_gb;
        r.program.encoder.quality = b.program.encoder.quality;
        r.iso.encoder.quality = b.iso.encoder.quality;
    });
    let mut body = col().child(group_with("Recording", Some(reset), rows).child(hint(
        "Isocast stops recording cleanly when free space falls below this limit.",
    )));
    let mut rows = vec![toggle(
        "program",
        "Record program",
        program.enabled,
        |d, on| d.setup.recording.program.enabled = on,
    )];
    if program.enabled {
        rows.extend(encoder(rec, false));
    }
    let reset = revert("program", |r, b| {
        let q = r.program.encoder.quality;
        r.program.clone_from(&b.program);
        r.program.encoder.quality = q;
    });
    body = body.child(group_with("Program", Some(reset), rows));
    let mut rows = vec![toggle(
        "iso",
        "Record separate ISO files",
        iso.enabled,
        |d, on| d.setup.recording.iso.enabled = on,
    )];
    if iso.enabled {
        rows.extend(encoder(rec, true));
        rows.push(toggle(
            "filtered",
            "Record with filters",
            iso.filtered,
            |d, on| d.setup.recording.iso.filtered = on,
        ));
        rows.extend(iso_sources(d));
    }
    let reset = revert("iso", |r, b| {
        let q = r.iso.encoder.quality;
        r.iso.clone_from(&b.iso);
        r.iso.encoder.quality = q;
    });
    body = body.child(group_with("ISO Recording", Some(reset), rows));
    let reset = revert("replay", |r, b| r.replay.clone_from(&b.replay));
    body.child(
        group_with(
            "Replay Buffer",
            Some(reset),
            [
                setting(
                    "Maximum replay time",
                    units(
                        number(
                            d,
                            "replay/time",
                            "Replay time in seconds",
                            rec.replay.seconds,
                            replay::MIN_SECONDS..=replay::MAX_SECONDS,
                            |d, n| d.setup.recording.replay.seconds = n,
                        ),
                        "s",
                    ),
                ),
                setting(
                    "Maximum memory",
                    units(
                        number(
                            d,
                            "replay/memory",
                            "Replay memory in MB",
                            rec.replay.max_memory_mb,
                            16..=8192,
                            |d, n| d.setup.recording.replay.max_memory_mb = n,
                        ),
                        "MB",
                    ),
                ),
            ],
        )
        .child(hint(
            "Changes take effect the next time the replay buffer starts.",
        )),
    )
}

fn variable(codec: Codec) -> bool {
    matches!(codec, Codec::Hevc | Codec::H264)
}

fn encoder(rec: &Recording, iso: bool) -> Vec<El> {
    let key = if iso { "iso" } else { "program" };
    let (codec, container, depth) = if iso {
        let e = &rec.iso.encoder;
        (e.codec, e.container, e.depth())
    } else {
        let e = &rec.program.encoder;
        (e.codec, e.container, e.effective_bit_depth())
    };
    let os = engine::os();
    let options = Codec::options()
        .into_iter()
        .filter(|c| match os {
            EngineOs::Linux => c.codec == Codec::H264,
            EngineOs::Windows => variable(c.codec),
            _ => true,
        })
        .map(|c| (c.codec, c.label));
    let mut rows = vec![setting(
        "Encoder",
        choices(
            &format!("{key}/codec"),
            Some(codec),
            options,
            move |d, v| {
                let rec = &mut d.setup.recording;
                if iso {
                    let e = &mut rec.iso.encoder;
                    e.codec = v;
                    if !v.containers().contains(&e.container) {
                        e.container = Container::Mov;
                    }
                    if (v == Codec::H264 && e.bit_depth.is_some())
                        || (os != EngineOs::Macos && e.depth() == 10)
                    {
                        e.bit_depth = Some(8);
                    }
                } else {
                    let e = &mut rec.program.encoder;
                    e.codec = v;
                    if !v.containers().contains(&e.container) {
                        e.container = Container::Mov;
                    }
                    if v == Codec::H264 {
                        e.bit_depth = 8;
                    }
                }
            },
        ),
    )];
    if !variable(codec) {
        rows.push(setting(
            "Recording format",
            kit::label("MOV · 10-bit · Fixed quality"),
        ));
        return rows;
    }
    rows.push(setting(
        "Recording format",
        choices(
            &format!("{key}/container"),
            Some(container),
            [(Container::Mov, "MOV"), (Container::Mp4, "MP4")],
            move |d, v| {
                if iso {
                    d.setup.recording.iso.encoder.container = v;
                } else {
                    d.setup.recording.program.encoder.container = v;
                }
            },
        ),
    ));
    let promoted =
        !iso && rec.program.encoder.quality == EncoderQuality::Preset(QualityPreset::Incredible);
    let control = if codec == Codec::H264 {
        kit::muted("8-bit only")
    } else if promoted {
        kit::muted("10-bit at Incredible quality")
    } else if iso && os != EngineOs::Macos && depth == 8 {
        kit::muted("8-bit screen capture")
    } else {
        let options = [(8, "8-bit"), (10, "10-bit")]
            .into_iter()
            .filter(move |(v, _)| *v == 8 || !iso || os == EngineOs::Macos);
        choices(
            &format!("{key}/depth"),
            Some(depth),
            options,
            move |d, v| {
                if iso {
                    d.setup.recording.iso.encoder.bit_depth = Some(v);
                } else {
                    d.setup.recording.program.encoder.bit_depth = v;
                }
            },
        )
    };
    rows.push(setting(
        if iso {
            "Screen / ISO depth"
        } else {
            "Colour depth"
        },
        control,
    ));
    rows
}

fn iso_sources(d: &Draft) -> Vec<El> {
    let mut rows = vec![];
    let iso = &d.setup.recording.iso;
    for src in d.setup.sources.iter().filter(|src| src.kind.has_video()) {
        let on = iso.sources.contains(&src.id);
        let id = src.id.clone();
        rows.push(toggle(
            &format!("iso/source/{id}"),
            model::source_name(src),
            on,
            move |d, on| {
                let ids = &mut d.setup.recording.iso.sources;
                ids.retain(|v| v != &id);
                if on {
                    ids.push(id.clone());
                }
            },
        ));
        if !on {
            continue;
        }
        let id = src.id.clone();
        let selected = iso.audio_for(src, src.kind.has_audio());
        let mut tracks = row()
            .flex_wrap()
            .shrink()
            .gap(4.0)
            .justify_end()
            .child(super::choice(
                format!("settings/iso/{id}/shared"),
                "Same as others",
                !iso.source_audio.contains_key(&id),
                move |s| {
                    change(s, |d| {
                        d.setup.recording.iso.source_audio.remove(&id);
                    })
                },
            ));
        for audio in d.setup.sources.iter().filter(|a| a.kind.has_audio()) {
            let id = src.id.clone();
            let track = audio.id.clone();
            // An explicit own-sound override wins over the per-file list.
            if id == track && src.audio.iso.is_some() {
                tracks = tracks.child(kit::muted(if selected.contains(&track) {
                    "Own audio on"
                } else {
                    "Own audio off"
                }));
                continue;
            }
            tracks = tracks.child(
                super::choice(
                    format!("settings/iso/{id}/track/{track}"),
                    model::source_name(audio),
                    selected.contains(&track),
                    move |s| {
                        change(s, |d| {
                            let Some(src) = d.setup.source(&id) else {
                                return;
                            };
                            let mut list =
                                d.setup.recording.iso.audio_for(src, src.kind.has_audio());
                            if let Some(i) = list.iter().position(|x| x == &track) {
                                list.remove(i);
                            } else {
                                list.push(track.clone());
                            }
                            d.setup.recording.iso.source_audio.insert(id.clone(), list);
                        })
                    },
                )
                .max_w(210.0),
            );
        }
        rows.push(setting("ISO audio", tracks));
    }
    if rows.is_empty() {
        rows.push(band().child(kit::muted("No video sources yet.")));
    }
    rows
}
