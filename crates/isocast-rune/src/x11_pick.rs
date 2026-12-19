//! A separate process for isocastd's X11 chooser. The engine retains the
//! live X connection and accepts only an index into its original list.
use std::{cell::Cell, rc::Rc};

use anyhow::{Result, ensure};
use rune::{AppSpec, Cx, El, Key, KeyEvent, Tx, col, row};

use crate::{FONTS, kit, scenes};

struct Picker {
    heading: String,
    labels: Vec<String>,
    selected: usize,
    answer: Rc<Cell<isize>>,
}

fn record(s: &mut Picker, tx: &mut Tx) {
    s.answer.set(s.selected as isize);
    tx.quit();
}

fn key(s: &mut Picker, event: &KeyEvent, tx: &mut Tx) -> bool {
    let last = s.labels.len() - 1;
    match event.key {
        Key::Escape => tx.quit(),
        Key::Enter => record(s, tx),
        Key::Home | Key::End | Key::Up | Key::Down => {
            s.selected = match event.key {
                Key::Home => 0,
                Key::End => last,
                Key::Up => s.selected.saturating_sub(1),
                _ => (s.selected + 1).min(last),
            };
            let id = format!("choice:{}", s.selected);
            tx.focus(&id, true);
            tx.scroll_into_view(id);
        }
        _ => return false,
    }
    true
}

fn view(s: &Picker, _: &mut Cx<Picker>) -> El {
    let mut choices = col()
        .key("choices")
        .role("listbox")
        .label(&s.heading)
        .w_full()
        .min_h(0.)
        .grow(1.)
        .fill(kit::inset())
        .radius(6.)
        .padding(4.)
        .scroll(Default::default());
    for (i, label) in s.labels.iter().enumerate() {
        let selected = i == s.selected;
        choices.push_child(
            scenes::list_row(selected)
                .key(format!("choice:{i}"))
                .role("option")
                .label(label)
                .help(label)
                .focusable(true)
                .tab_always(selected)
                .a11y_selected(selected)
                .px(8.)
                .child(kit::label(label).grow(1.).shrink().truncate_fade())
                .on_press(move |s: &mut Picker| s.selected = i),
        );
    }
    col()
        .w_full()
        .h_full()
        .padding(16.)
        .gap(12.)
        .fill(kit::panel())
        .on_mount(|s: &mut Picker, tx| tx.set_title(format!("Isocast — {}", s.heading)))
        .child(kit::title(&s.heading))
        .child(choices)
        .child(
            row()
                .w_full()
                .gap(8.)
                .justify_end()
                .child(
                    kit::button("cancel", "Cancel", |_| {})
                        .on_press(|_: &mut Picker, tx: &mut Tx| tx.quit()),
                )
                .child(kit::primary("record", "Record", |_| {}).on_press(record)),
        )
}

pub fn run() -> Result<()> {
    let (heading, labels): (String, Vec<String>) =
        serde_json::from_reader(std::io::stdin().lock())?;
    ensure!(!labels.is_empty(), "No X11 targets to choose from");
    // Rune normally ends the process directly on quit. Let try_run return
    // so every close path sends exactly one answer to the waiting engine.
    rune::orderly_exit();
    let answer = Rc::new(Cell::new(-1));
    let height = 152. + scenes::ROW * (labels.len().min(8) - 1) as f32;
    AppSpec {
        fonts: FONTS,
        families: ("Mona Sans", "Martian Mono"),
        min_size: Some((320., 152.)),
        on_key: Some(key),
        ..AppSpec::without_init("Isocast", (424., height), view)
    }
    .with_state(Picker {
        heading,
        labels,
        selected: 0,
        answer: answer.clone(),
    })
    .args([])
    .try_run()
    .map_err(anyhow::Error::msg)?;
    println!("{}", answer.get());
    Ok(())
}
