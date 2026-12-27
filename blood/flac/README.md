# `blood/flac` — Optional Blood `v0.0.21` FLAC & Offline Audio QA

Two standalone, optional Blood `v0.0.21` audio components for Isocast. Nothing
outside `blood/flac/` is modified; `cargo build` stays 100% Blood-optional.

1. **`libisoflac.a` + `isoflac.h`** (`isoflac/`, `caps: []`, zero `unsafe`):
   C11 static library wrapping Blood's SIMD `pkg/flac` (`Encoder.new`,
   `Encoder.dfla`, `Encoder.encode_frame_into`, `i32x8`/`f64x4`/`u32x8`).
   Streams 16/24-bit signed little-endian PCM (1–8 channels, 4,096-sample
   blocks, `1..=1,048,575` Hz; Isocast uses 48 kHz) with **0 heap allocations**
   per frame after `isoflac_encoder_open`, emits ISOBMFF `dfLa` (42 B payload /
   50 B box) and `fLaC` `AudioSampleEntry` v0 (86 B) boxes, and provides a
   caller-owned-sink chunked `.flac` stream writer.
   - **`isocast-flac`** (`cli/`, `caps: [.Env, .Fs, .Stdio]`, zero FFI):
     standalone `libSystem`-only CLI for streaming WAV/raw PCM ↔ `.flac`
     (`encode`, `decode`, `verify`), `dfLa` extraction (`dfla`), and direct
     ISOBMFF `fLaC`+`dfLa` MP4 muxing/verification (`mux-mp4`, `check-mp4`),
     with pretty `--json` output on every subcommand.
2. **`isocast-audio-qa`** (`audio_qa/`, `caps: [.Env, .Fs, .Stdio]`, zero FFI):
   standalone `libSystem`-only offline post-take and E2E audio QA CLI wrapping
   Blood's `pkg/audio/verify` (`audio.analyze_qa_loop`,
   `audio.Buffer.stitched_wrap_clicks`, `audio.measure_lufs`,
   `audio.KWeightHopMeter`). Reports ITU-R BS.1770-4 integrated, max short-term
   (3 s), and max momentary (400 ms) LUFS, 4× oversampled true peak (dBTP),
   LRA, DC offset (max and per-channel), exact clipping (both `+FS` and `-FS`
   on integer PCM, `|x| >= 1.0` on float), silence/dropout gap spans, and
   click/seam discontinuities for WAV and raw `f32le`/`s16le`/`s24le` (file or
   `-` stdin, 1–8 channels), with pretty `--json` output and `--strict`.

## Staging & Building

`pkg/flac` and `pkg/audio` are not bundled in Blood `0.0.21`'s `std-store`.
`fetch-pkgs.sh` stages 54 unmodified, SHA-256-pinned files (714,898 B, MIT) from
`anomalyco/blood` tag `v0.0.21` (`37743b769c9addf5c6ed0357caede6d6e8979992`)
into gitignored `pkg/` (12 `pkg/flac`, 41 `pkg/audio`, plus `LICENSE`):

```sh
cd blood/flac
./fetch-pkgs.sh                    # or: ./fetch-pkgs.sh --from /path/to/blood
MACOSX_DEPLOYMENT_TARGET=14.0 ./build.sh
```

`build.sh` produces `out/libisoflac.a` (`--release --opt 3 --lto thin --emit
staticlib --rt-prefix isoflac`, `strip -S -x` + `ranlib`),
`out/isoflac.generated.h`, `out/isoflac.h`, `out/isocast-flac`, and
`out/isocast-audio-qa` (`--release --opt 3 --lto full`, stripped and ad-hoc
signed on macOS), asserts `LC_BUILD_VERSION` `minos` on every `.o` member and
binary, and compiles `isoflac.generated.h` + `isoflac.h` together under
`clang -std=c11 -Wall -Wextra -Werror -Wpedantic -fsyntax-only`.

> **Do not pass `BLOOD_LIB_LTO=full` on macOS with Blood `0.0.21`:** `--emit
> staticlib --rt-prefix isoflac --lto full` writes an LLVM bitcode wrapper
> `prelink.o` (no `LC_BUILD_VERSION`) and drops the `ld -r -alias` prefixed
> runtime hooks (`isoflac_thread_enter`, `isoflac_thread_leave`,
> `isoflac_last_trap_code`). `--lto thin` (the default on macOS; `off` elsewhere) emits a single native
> arm64 Mach-O `prelink.o` with `minos 14.0` and all 26 `_isoflac_*` exports.

Note on `pkg/audio` staging: `pkg/audio/verify/qa.blood:134` calls
`Buffer.seam_delta` in `pkg/audio/score/bounce.blood:12`, pulling in `score/`
and `dsp/synth/`, and `pkg/audio/package.blood` requires every explicit `Batch`
glob (`sample/*.blood`, `tests/*.blood`) to match at least one file. To keep
`pkg/audio/package.blood` unmodified, `pkg.sha256` includes
`audio/sample/sfz.blood` and `audio/tests/signals.blood` (helper functions
only; zero `test` blocks). Unused code is excluded from `isocast-audio-qa` by
reachability and LTO.

### Check, Lint & Test

```sh
blood --all-errors load .
blood --all-errors check isoflac cli audio_qa
blood lint isoflac cli audio_qa
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 blood test --engine native --release isoflac cli audio_qa
blood test --engine native --release --asan isoflac cli audio_qa
```

## `libisoflac.a` C11 ABI & Usage

See `isoflac.h` for the full contract and constants.

- **Runtime hooks (`--rt-prefix isoflac`):** call `isoflac_thread_enter()` once
  per foreign host thread before using the library and `isoflac_thread_leave()`
  before the thread exits. Every `blood_*` symbol is localized inside
  `prelink.o`; only the 21 `isoflac_*` API functions and 5 prefixed runtime
  hooks are exported.
- **Handles:** generational, type-tagged `uint64_t` via `std.hot` with a
  precomputed `BoxKey` (no per-call BLAKE3, no heap allocation on claim).
  Handles may move across threads; concurrent access returns `ISOFLAC_ERR_BUSY`
  (`-5`).
- **Frame mode (MP4/MKV):** `isoflac_encoder_open` →
  `isoflac_encoder_encode_frame` (4,096 samples/ch, optional shorter final
  frame `1..=4095`, `out_len >= isoflac_encoder_max_frame_bytes(h)`) →
  `isoflac_encoder_dfla` (42 B) / `isoflac_encoder_dfla_box` (50 B) /
  `isoflac_encoder_mp4_sample_entry` (86 B) → `isoflac_encoder_close`.
- **Standalone `.flac` stream writer:** optional `isoflac_stream_begin` →
  `isoflac_stream_push` (any frame-aligned chunk size; size `out` with
  `isoflac_stream_push_bound`) → `isoflac_stream_finish` (flushes tail and
  writes the finalized 42 B header with `min_frame`, `max_frame`,
  `total_samples`, and MD5 for the caller to `pwrite` at offset 0).
- **Real-time & Darwin symbol note:** `libisoflac.a`, `isocast-flac`, and
  `isocast-audio-qa` link only `/usr/lib/libSystem.B.dylib`, but Blood's
  runtime directly imports `___ulock_wait`, `___ulock_wake`, `_sched_yield`,
  and `_dlsym` (visible in `nm -u`). Run `libisoflac.a` on a dedicated encoder
  worker thread, never on a real-time audio callback thread, and account for
  `__ulock_*` being private Darwin APIs if targeting the Mac App Store.

## Platform Support (Blood `v0.0.21`)

| Target | `--emit staticlib` | Notes |
|---|---|---|
| macOS arm64 (`aarch64-apple-darwin`) | Supported (verified) | `minos 14.0` via `MACOSX_DEPLOYMENT_TARGET=14.0` (1/1 `prelink.o` and 41/41 unprefixed `.o`) |
| Other Apple arm64 slices (iOS, etc.) | Supported by compiler | Untested here |
| Linux ELF (`x86_64`, `aarch64`, glibc/musl) | Supported by compiler | Per `compiler/drive/build/targets.blood:273` and `blood guide ffi` (not Android); untested here |
| macOS x86-64 (`x86_64-apple-darwin`) | Refused (`rc=1`) | arm64 Apple slices only |
| Windows (`x86_64-pc-windows-msvc`) | Refused (`rc=1`) | No staticlib writer in `v0.0.21`; `build.sh` (Git Bash) and `../build-windows.ps1` emit `isoflac.dll` (+ `isoflac.lib` import library) via `--emit cdylib`, plus `isocast-flac.exe` and `isocast-audio-qa.exe` |

## `crates/isocast-mux/src/mp4.rs` Integration Hook (Future Opt-In)

`crates/isocast-mux` is untouched here. To wire `libisoflac.a` behind a
default-off `blood-flac` Cargo feature (MP4 only; `ffmpeg` rejects FLAC in
QuickTime `.mov` with `flac only supported in MP4.`):

1. **Sample entry (`mp4.rs:1696-1734`, next to `aac_sample_entry`):** add
   `flac_sample_entry(channels: u16, bits_per_sample: u16, sample_rate: u32, dfla_42: &[u8; 42])`
   for `Container::Mp4` only (or use `isoflac_encoder_mp4_sample_entry` for the
   exact 86-byte `fLaC` box: 8 B header + 28 B `AudioSampleEntry` v0 with
   `channelcount` at offset 24, `samplesize = bits_per_sample` at offset 26,
   `samplerate = sample_rate << 16` at offset 32, and 50 B `dfLa` child at
   offset 36).
   - **Important:** `isoflac_encoder_dfla` (and `flac.Encoder.dfla()`) returns
     the 42-byte `dfLa` **full-box payload** (already starting with 4 zero
     `version`/`flags` bytes). Wrap it with `boxed(b"dfLa", &dfla_42)` — **not**
     `full(b"dfLa", 0, 0, &dfla_42)`, which would duplicate `version`/`flags`.
   - `mp4.rs:928-931` already reads `channels: be16(entry, 24)?`, matching
     `fLaC` `AudioSampleEntry` v0.
2. **Validation (`mp4.rs:1123-1142`, `validate_entry`):** allow `b"fLaC"`
   entries with `1..=8` channels, `48_000` Hz, `samplesize` in `{16, 24}`, and
   a valid 50-byte `dfLa` child (upfront `total=0` / zero MD5 during recording;
   optional finalized `dfLa` when writing the closing `moov`).
3. **Sync & priming (`mp4.rs:219-221`, `1488`):** every FLAC frame is a
   random-access sync sample (`sync = true`, `duration = 4096` or tail count)
   with zero encoder delay (`Track.skip = 0`). Update the error message at
   `mp4.rs:220` from "AAC packets" to "audio packets".

## CLI Examples

```sh
# Encode, verify, decode, and inspect dfLa
./out/isocast-flac encode take.wav -o take.flac --dfla take.dfla --json
./out/isocast-flac verify take.flac --json
./out/isocast-flac decode take.flac -o roundtrip.wav --json
./out/isocast-flac dfla take.flac --sample-entry --json

# Direct ISOBMFF fLaC+dfLa MP4 mux and frame-level check
./out/isocast-flac mux-mp4 take.wav -o take.mp4 --json
./out/isocast-flac check-mp4 take.mp4 --json

# Offline audio QA (WAV or raw PCM; exit 1 on failure with --strict, 2 on bad args/IO)
./out/isocast-audio-qa take.wav --target-lufs -14 --lufs-tol 1.0 --strict --json
./out/isocast-audio-qa - --format s24le --rate 48000 --channels 1 --json < mic.raw
```

### `isocast-audio-qa` Notes vs Raw `pkg/audio/verify`

- **Mono loudness:** `pkg/audio`'s `decode_wav` duplicates mono into both `L`
  and `R`, inflating BS.1770-4 LUFS by `+3.01` LU. `isocast-audio-qa` loads
  mono as `(x, 0.0)` for exact 1-channel LUFS/LRA/true peak, computes mono RMS
  directly, offsets `sub`/`low`/`mid`/`high` spectral bands by `+3.01` dB, and
  reports `stereo_correlation: null`.
- **3–8 channels:** uses `audio.k_weight_stage1`/`k_weight_stage2` with
  BS.1770-4 Table 3 channel weights (`1.0` L/R/C, `0.0` LFE, `10^(1.5/10)`
  surrounds) and pairwise `audio.measure_lufs` for 4× true peak.
- **Integer clipping:** `pkg/audio`'s `measure_lufs` checks `|x| >= 1.0`, which
  misses `+32767/32768` and `+8388607/8388608`. `isocast-audio-qa` counts both
  positive and negative full-scale rails during decode.
- **Short-term LUFS & silence:** adds 3.0 s (`30 × 100 ms`) `max_short_term_lufs`
  (`null` for clips `< 3 s`) and classifies silence spans as `leading`,
  `dropout` (interior), `trailing`, or `full`. Pass `--allow-dropouts` for
  natural speech with pauses.
