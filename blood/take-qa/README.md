# `isocast-take-qa` (`blood/take-qa`)

Fast, standalone, strictly read-only offline inspector and integrity verifier
for Isocast recordings (`.mp4`/`.mov`), take manifests (`.session.json`), and
exported NLE timelines (`.fcpxml`, `.xml` XMEML, `.otio`).

Written in Blood `v0.0.28` using only `std` (zero external dependencies, zero
FFI, zero `ffmpeg`, `/usr/lib/libSystem.B.dylib` only on macOS, `minos 14.4`).
Untrusted string keys always use SipHash-seeded `std.SecureMap` (never
`std.Map`, `std.Set`, or `std.OrderedMap`). Every open uses `O_NONBLOCK`
(`ReadNonBlock` / `ReadNonBlockNoFollow`) plus `fstat` regular-file checks, so
FIFOs, devices, sockets, and directories never block. It never writes to or
modifies a take.

## Build and test

```sh
cd blood/take-qa
./build.sh                                             # -> ./out/isocast-take-qa (-Oz, --lto full)
BLOOD_OPT=3 BLOOD_LTO=full ./build.sh                  # optional -O3 build
blood load . && blood lint --dead --entry isocast_take_qa.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 blood test --engine native .
```

Environment overrides for `build.sh`: `BLOOD`, `OUT_DIR`,
`MACOSX_DEPLOYMENT_TARGET` (default `14.4` on Darwin), `BLOOD_OPT` (default
`z`), `BLOOD_LTO` (default `full`), and `BLOOD_SKIP_LOAD` (default `0`).

## Commands

Every data command accepts `--json` (compact), `--pretty` (2-space indented,
implies `--json`), and `--strict` (warnings and unfinalized files exit `1`).

Exit codes: `0` ok, `1` check failed, `2` usage or I/O error.

### `inspect <file.mp4|mov>`

Seeking, O(1)-memory box walk and sample-table verifier. Never reads `mdat`
payloads; streams `moov`, `moof`, `stts`, `stss`, `elst`, and lockstep
`stsc` + `stsz` + `stco`/`co64` through fixed 64 KiB windows.

- Supports `>4 GiB` 64-bit `largesize` boxes and `co64` with checked 64/128-bit
  arithmetic; rejects `size == 0`, `size < header`, truncated, overflowing,
  duplicate singleton, and overlapping boxes/chunks.
- Reports `brand` (`isoc`, `isw2`, or `major_brand` such as `mp42`/`qt  `),
  `compatible_brands`, and `state`: `complete`, `fragmented_recoverable`,
  `placeholder`, `torn_tail`, `sealed_tail`, or `corrupt`.
- Understands both Isocast crash-safe writers:
  - `isoc` (macOS `CrashSafeWriter`): 16-byte `free` placeholder (including
    torn `free`->`mdat` patches and unpatched final `moov`), `moof`/`mdat`
    with atomic per-fragment staging, 2112-sample AAC priming / video shift,
    and `!` tail seals.
  - `isw2` (`isocast-mux`): per-track `isct` v1, final-`moov` `isfn` v1
    (including `recovered_sealed_tail`), `free`->`moof` (and torn publication
    kinds) verified against the 64-byte `icmt` v1 SHA-256 commit trailer, and
    `!` tail seals (checked before size/data/trailer, including 5-byte tails).
- Reports per-track codec (`avc1`/`avc3`/`hvc1`/`hev1`/`apcn`/`apcs`/`apch`/
  `apco`/`ap4h`/`ap4x`/`mp4a`/`fLaC`), dimensions, channels, sample rate,
  timescale, `stts` duration/min/max/nominal/VFR/dropped-slot gaps, `stss`
  keyframes and max GOP (absent `stss` = all-sync), `elst` v0/v1 leading empty
  edits and priming, `stco`/`co64` + `stsz` bounds inside `mdat`, RFC 9639
  `dfLa` `STREAMINFO` validation (including MD5 and `total_samples`), and
  per-pair A/V start/end drift in milliseconds.

### `check-take <take.session.json | folder>`

Validates a v1 `.session.json` manifest (4 MiB and depth-32 caps, duplicate
JSON keys rejected, `..`/absolute/backslash/drive/NUL/symlink paths refused),
inspects every referenced media file, and cross-checks `status`,
`duration_seconds`, optional `committed_seconds` /
`pauses[].recoverable_seconds_at_pause`, dimensions, `fps`, `frames`, track and
channel counts, `markers`, `pointer`, `video_recovery` (`ended_early`,
`resumed`, `rollover`, forward-compatible unknown enum strings), and
ISO-vs-program A/V alignment.

### `check-nle <file.fcpxml|xml|otio> [--take <dir>]`

Bounded structural check (16 MiB cap, depth 64). The built-in non-recursive
XML 1.0 parser accepts bare `<!DOCTYPE name>` and rejects DTD internal subsets,
`<!ENTITY`, `SYSTEM`/`PUBLIC`, unknown entities, invalid numeric character
references, duplicate attributes, NULs, and invalid UTF-8. Checks finite
non-negative durations/offsets, overlapping clips on the same spine/lane/track,
broken references/links, and duplicate overlapping audio references (respecting
XMEML `sourcetrack/trackindex` for Resolve mono-split tracks and OTIO
`metadata.isocast.audio_track`). With `--take <dir>`, verifies each referenced
media file exists inside `<dir>` (no symlink/traversal escapes, cached once per
file) and satisfies `source_in + duration <= media duration`.

### `boxes <file.mp4|mov> [--depth N]`

Prints a compact box tree up to depth `N` (`0..=16`, default `8`) without
reading `mdat` payloads.

## Safety caps

| Limit | Value |
|---|---:|
| Box depth / count | 16 / 262,144 |
| Tracks / `mdat` spans | 64 / 65,536 |
| `moov` / `moof` / `stsd` / `ftyp` | 64 MiB / 64 MiB / 4 MiB / 4 KiB |
| `elst` entries | 4,096 |
| Manifest size / depth / files | 4 MiB / 32 / 256 |
| NLE size / depth / XML nodes / attrs | 16 MiB / 64 / 131,072 / 262,144 |
| Stored `issues` (counts remain exact) | 128 |
