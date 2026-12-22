# Scene design guide

How to make someone's Isocast scenes look made by a good designer who knows them.
Less is more. Numbers are pixels at 1920×1080, or 1080×1920 when vertical; scale
them for other sizes.

## Their look comes first

1. `call` the method `get` with `{"resolved": true}` for places, fonts and
   colours. `snapshot` each scene and the logo, and look at them.
2. Take the look from them:
   - **Background:** the one in their other scenes, else the darkest plain tone
     in their screen, overlay or logo.
   - **Typeface and weight:** those of their text, else the closest installed
     to their logo's lettering.
   - **Accent:** the colour of their logo or border.
   - Their logo in its usual corner, their borders and margins too. Leave the
     scenes they made as they are unless they ask.
3. Someone with nothing yet gets `#121212`, `#f2f2f2`, Helvetica Neue 700, and
   one accent that suits what they do.
4. Make what they asked for, not more, from facts you were given. No invented
   handle, slogan, schedule or countdown length.

## Rules

- **Few things.** A name plate is the name. An empty area can stay empty. To tidy
  a scene, keep only what they named.
- **One idea on a full-screen card**, so it is theirs and not a template. One of
  these, never two:
  - the line much larger than anything else, up to 280
  - their logo large, the line at 96
  - with no logo, the card filled with their accent, the line in `#121212`
  - one detail in their accent, made from what they do or their logo and part of
    the line, not beside it
- **One typeface, two sizes:** 96 or more for what is read first, 40 to 56 for
  the rest.
- **Nothing under 36, chat not under 28.**
- **Real margins.** Theirs, or 48 from every edge; 24 between things, edges
  exactly in line. Left-align text, or centre it alone.
- **Text over video sits on a plain, solid panel**, at 4.5:1 or more.
- **The main picture is as large as it goes.** A game or a camera fills the
  canvas. A camera on top of it has a 4 px border, in the one of their colours
  that shows, in a corner the game's bars and map leave free. Code gets a column
  beside it. `fit: "contain"` for screens, `"cover"` for cameras.
- **Calm motion or none:** a fade when something comes in
  (`"show_transition": {"kind": "fade", "duration_ms": 300}`), nothing that loops.

## Don't

- gradients, glows, blurs, glass, vignettes, particles, shadows, outlines
- rounded cards, panels inside panels
- pills, badges, dots, "LIVE" stickers, small all-caps labels, emoji, icons
- dashes, side bars, dividers and brackets as decoration
- captions that say what is there ("Twitch chat"), filler ("Grab a coffee")

## Shapes

Put their values in for `THEIR_…`. Two starting screens, one idea each: examples,
not shapes to copy. Their logo, if it stays sharp:

```json
{"id": "starting-soon", "name": "Starting soon", "items": [
  {"id": "background", "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080},
   "style": {"background": "THEIR_BACKGROUND"}},
  {"source": "THEIR_LOGO", "fit": "contain", "align": "left",
   "rect": {"x": 48, "y": 400, "width": 1100, "height": 240}},
  {"id": "message", "layout": {"position": "absolute", "left": 48, "bottom": 48},
   "content": {"kind": "text", "text": "Starting soon", "font": "THEIR_FONT",
               "size": 96, "weight": "THEIR_WEIGHT", "color": "THEIR_TEXT"}}]}
```

The line, on `"background": "THEIR_ACCENT"` (`padding` keeps tight lines whole):

```json
{"id": "message", "layout": {"position": "absolute", "left": 8, "bottom": 0},
 "content": {"kind": "text", "text": "Starting\nsoon", "size": 280, "padding": 40,
             "weight": "THEIR_WEIGHT", "line_height": 1, "color": "#121212"}}
```

A name on a camera, in `#121212` or `#f2f2f2`, whichever reads better:

```json
{"id": "name-plate", "style": {"background": "THEIR_ACCENT"},
 "layout": {"position": "absolute", "left": 48, "bottom": 48, "display": "flex",
            "padding": [16, 28]},
 "children": [{"id": "name", "layout": {},
   "content": {"kind": "text", "text": "THEIR NAME", "size": 56}}]}
```

Code, camera and chat, on their background. Screen and column both run from 135
to 945: the chat gets what the camera leaves, in its source and its rect. Mirror
it to have the camera on its usual side:

```json
{"sources": [{"id": "chat", "kind": "chat", "channel": "THEIRS",
              "width": 360, "height": 516, "text_size": 28}],
 "scenes": [{"id": "coding", "items": [
   {"source": "screen", "fit": "contain",
    "rect": {"x": 48, "y": 135, "width": 1440, "height": 810}},
   {"source": "camera", "fit": "cover",
    "rect": {"x": 1512, "y": 135, "width": 360, "height": 270}},
   {"source": "chat", "fit": "none",
    "rect": {"x": 1512, "y": 429, "width": 360, "height": 516}}]}]}
```

## Vertical (TikTok, Shorts, Reels)

The apps draw over the top 270, the bottom 670 and the right 130, and show the
title, name and chat themselves: leave those out. The top 270 is plain background,
the screen starts there, and the camera runs from under it to the bottom edge with
the whole face above 1250:

```json
{"vertical": {"width": 1080, "height": 1920, "follow_main": true},
 "scenes": [{"id": "coding", "vertical": {"items": [
   {"id": "background", "rect": {"x": 0, "y": 0, "width": 1080, "height": 1920},
    "style": {"background": "THEIR_BACKGROUND"}},
   {"source": "screen", "fit": "cover", "crop": {"left": 340, "right": 760},
    "rect": {"x": 0, "y": 270, "width": 1080, "height": 480}},
   {"source": "camera", "fit": "cover",
    "rect": {"x": 0, "y": 750, "width": 1080, "height": 1170}}]}}]}
```

Give every scene one. `crop` cuts source pixels before `fit`: crop the screen
until its text is 28 or larger, and the camera until the face is high enough.
`snapshot` shows it with `"canvas": "vertical"`.

## Before you say it's done

1. `snapshot` at full width and read every word. Remove each item you wouldn't
   miss.
2. Fix what `look` in the reply lists: it was measured on the picture.
3. Say briefly what you made, and what you left out because you didn't know it.
