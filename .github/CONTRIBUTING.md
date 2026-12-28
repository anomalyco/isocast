# Contributing to Isocast

Thanks for helping. We want contributions that are easy to review and
clearly work, so this page is short, and its rules are firm. CI checks most
of them for you.

## Coding agents are encouraged

Isocast is built by coding agents, and we expect most contributions to be
written with one. Please do.

- **Use the latest state-of-the-art model, at its highest reasoning
  setting.** Older or smaller models make more mistakes. Agents are very
  good at this work when they're the best available.
- **Point your agent at this guide.** Follow the [project rules](#rules-of-the-project)
  and [build and check](#build-and-check) instructions below.
- **The evidence is the agent's job.** Have it run the real commands, take
  the screenshots, read the `ffprobe` output and measure before and after,
  then paste the results into the pull request.
- **You are responsible for what you submit.** Read it, and make sure the
  evidence is real. Pull requests with unverified machine output are
  closed.
- **No attribution needed.** Don't add AI co-author trailers or "generated
  with" lines to commits.

## What to send, and where

- **Small bug fixes and docs:** open a pull request directly.
- **Anything bigger** (features, new dependencies, refactors, UI changes
  beyond a fix): open an issue first and wait for a maintainer to add the
  `accepted` label. Bigger pull requests without an accepted issue are
  closed, so nobody's work goes to waste on something that won't land.
- **Questions and ideas:** use
  [Discussions](https://github.com/anomalyco/isocast/discussions).
- **Security problems:** report them privately, see
  [SECURITY.md](SECURITY.md).

## Evidence is required

Every pull request fills in the template's **How it was verified** section
with the commands you ran and what they printed. CI fails a pull request
when that section is empty.

- **UI changes** (the app's or the web app's UI) need before and after
  screenshots in the description. CI fails a UI pull request that has no
  image. See [Screenshots for UI changes](#screenshots-for-ui-changes).
- **Recording and streaming changes** need the real `isocast` commands you
  ran and the `ffprobe` output of the files: codec, size, frame rate,
  duration, and audio and video in step.
- **Performance claims** need before-and-after numbers from alternating
  runs on the same machine; on macOS, use `scripts/bench.py`.
- **Everything** passes `cargo fmt`, `cargo clippy --all-targets -- -D
  warnings` and `cargo test`.

## Rules of the project

- **Clean-room.** Never read or copy OBS Studio source code, or its shader,
  theme or UI files. OBS is GPL and Isocast is MIT OR Apache-2.0, so
  copying would change that. OBS's public documentation is fine, as is
  testing how OBS behaves.
- **One method table.** The app, the CLI and MCP are thin clients of one
  engine API. A new capability goes on the API, the CLI (with `--json`) and
  MCP, not only in the app.
- **Ids, not names.** Sources, scenes and clips are addressed by stable ids.
- **Agent-friendly errors.** An error names the field path and lists the
  valid options.
- **Never lose a recording.** Crash-safe writing, a disk-space check before
  starting, and dropped frames reported, never hidden.

## Build and check

You need a Rust stable toolchain and the prerequisites for your platform.
The platform workflows are the complete, tested reference for native
dependencies and extra checks:

- **macOS:** [`ci.yml`](workflows/ci.yml)
- **Linux:** [`linux-app.yml`](workflows/linux-app.yml), plus the `linux` and
  `linux-capture` jobs in [`windows.yml`](workflows/windows.yml)
- **Windows:** [`windows.yml`](workflows/windows.yml)

### macOS

You need an Apple-silicon Mac, macOS 14 or later, and the Xcode command-line
tools.

```sh
cargo build --release
scripts/sign-dev.sh target/release/isocastd   # the engine, as a signed dev app
scripts/app-dev.sh --release                  # the app, as ~/Applications/Isocast.app

cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

The CLI starts the engine from the signed dev app that `sign-dev.sh` makes.
macOS grants it screen recording, camera and microphone access once, and the
grants survive rebuilds as long as you sign again. After rebuilding the
engine, run `scripts/sign-dev.sh target/release/isocastd` and then
`target/release/isocast restart`.

### Linux

Install the packages from the `Linux build dependencies` step of
`linux-app.yml` (on Ubuntu 24.04: `sudo apt-get install build-essential
pkg-config libssl-dev libvulkan1 mesa-vulkan-drivers nasm cmake clang
libclang-dev libfontconfig1-dev libfreetype-dev libxkbcommon-dev
libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev
libgl1-mesa-dev libegl1-mesa-dev libpipewire-0.3-dev libgstreamer1.0-dev
libgstreamer-plugins-base1.0-dev libwebkitgtk-6.0-dev libgtk-4-dev`), then
build and check the app and engine:

```sh
cargo build --release --locked -p isocast-rune -p isocast-daemon -p isocast-cli -p isocast-browser -p isocast-media
cargo clippy --release --locked --all-targets -p isocast-rune -p isocast-protocol -p isocast-diagnostics -p isocast-browser -- -D warnings
cargo test --release --locked -p isocast-rune -p isocast-protocol -p isocast-diagnostics -p isocast-browser
```

`linux-app.yml` runs the app checks, native capture, media and snapshot
checks. The `linux` and `linux-capture` jobs in `windows.yml` run the daemon,
CLI, platform and end-to-end suites, and `ci.yml` runs formatting and the
portable crates. None needs a Mac.

### Windows

Use the stable MSVC Rust toolchain. `windows.yml` has the runner's full
dependency and package lists; it builds the native services and the app and
runs their clippy and tests. The portable crates
(`isocast-protocol`, `isocast-diagnostics`, `isocast-obsws`, `isocast-mux`,
`isocast-chat` and `isocast-remote`) also build and test on Linux and
Windows.

### Every platform

To test without touching your real setup, give the engine a socket of its
own, for example `ISOCAST_SOCKET=/tmp/try/engine.sock` on macOS or Linux.
Its setup and plugins then live beside that socket. Synthetic sources need
no permissions:
`isocast start --source test-pattern --source tone --seconds 5`.

If you change the CLI, the setup format or the MCP tools, regenerate the
reference docs. If you change dependencies, regenerate the notices:

```sh
cargo build --release -p isocast-cli && scripts/reference-docs.py
scripts/third-party-notices.sh
```

## Screenshots for UI changes

Build each revision as above and capture the same view on both.
For example, change the output name to `after.png` on your branch:

```sh
scripts/snapshot.sh --snapshot before.png --size 1440x900 --scale 2 --state studio
```

This draws one view of the app offscreen against a throwaway engine with
synthetic sources. Nothing opens on screen, and your own setup isn't
touched. `--state` opens a panel first, such as `settings`, `library` or
`properties:mic`. Live readouts (CPU, meters, the test pattern's frame
counter) differ from run to run. Drag the PNGs you need into the pull
request.

## How pull requests land

Until the alpha ends, Isocast's history is published as snapshots. An
accepted pull request is applied to the upstream branch with you kept as
the author. It appears in the next snapshot commit, and the pull request is
closed with a link to it.

## More

- [docs/architecture.md](../docs/architecture.md): how the engine and its
  clients fit together.
- [GitHub issues](https://github.com/anomalyco/isocast/issues): planned and ongoing work.

By contributing, you agree that your contribution is licensed under MIT OR
Apache-2.0, like the rest of Isocast.
