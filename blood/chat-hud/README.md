# `blood/chat-hud` — `isocast-chat-hud` (Blood v0.0.21)

Tiny, zero-Metal, floating macOS `chat_read` + `REC` / `LIVE` / `COVER` tally
window for Isocast, built on `blood/sdk` (`isocast_sdk`) with a minimal ARC
Objective-C `NSPanel` + CoreGraphics + `kqueue` shim (`native/`).

## Why flat 2D `NSPanel` instead of `pkg/ui`

In Blood `v0.0.21` (`37743b76`), `pkg/ui` is omitted from `std-store` (280
non-test files across `pkg/ui` and `pkg/abi`) and its macOS backend
(`pkg/ui/mac/shell_mac.m`, `pkg/ui/mac/metal_mac.m`) unconditionally backs
every window — including `OverlayHud` — with a `CAMetalLayer` and
`MTLCreateSystemDefaultDevice()`, with no 2D CoreGraphics backend. Creating a
Metal device pulls in Apple's per-process AGX baseline (measured 293.5 MiB
`phys_footprint` for a bare 420x536 `CAMetalLayer` `NSPanel` after one clear on
Apple Silicon, vs ~15–20 MiB here). Following `blood/projector`, `isocast-chat-hud` links only `AppKit`,
`Foundation`, `CoreGraphics`, and `CoreFoundation` — zero `Metal`, zero
`CAMetalLayer`, zero `WebKit`, and flat 2D rendering (`#0b0b0c` canvas,
`#141416` chrome, `1px` `#26262a` border, no gradients, glow, or shadows).

Note: `isocast-chat-hud` runs as a standalone companion process (not inside
Isocast's Seatbelt process-plugin sandbox), because the plugin sandbox denies
`com.apple.windowserver.active`.

## Privacy and `docs/chat.md` compliance

- Long-polls `chat_read` (`wait_seconds: 30`) on a dedicated non-blocking Unix
  socket alongside a filtered `watch` socket (`started`, `stopped`,
  `recording_paused`, `stream`, `cover_changed`, `scene_changed`) and a
  one-shot `status` snapshot (closed once answered).
- Single-threaded `kqueue` + main-queue `dispatch_source` +
  `NSApp nextEventMatchingMask:untilDate:distantFuture` — zero polling timers
  and zero idle wakeups while `chat_read` is parked.
- Drops matching older messages (`msg.seq < entry.seq`) on `removed`
  (`ids`, `author`, `all`, scoped to `site` and `channel`), and wipes the
  entire buffer on `missed: true`.
- Sanitizes all viewer text in Blood (strips controls, bidi overrides/isolates,
  and invisible format chars; caps combining marks at 4) and renders strictly
  as plain `NSAttributedString` with `NSWritingDirectionLeftToRight` (no HTML
  or markup parsing).
- **Zero chat bytes** are ever written to stdout, stderr, logs, `NSUserDefaults`,
  or disk; raw `chat_read` buffers are zeroized after parsing, and `restorable`
  is `NO`. `--stats` / `SIGUSR1` emits strictly numeric counters.
- `--demo` is strictly offline with synthetic sample messages, displays a
  `DEMO` badge and offline footer, and never lights `LIVE`.

## Build and run

```sh
BLOOD=blood ./blood/chat-hud/build.sh all
./blood/chat-hud/out/isocast-chat-hud --always-on-top --size 380x540
./blood/chat-hud/out/isocast-chat-hud --demo --size 400x560
```
