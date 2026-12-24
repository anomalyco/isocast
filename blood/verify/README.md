# Isocast Formal Verification Suite (`blood/verify`)

Standalone, optional [Blood](https://github.com/anomalyco/blood) `v0.0.21`
model-checking and deterministic fault-simulation suite for Isocast's core
state machines. It uses `pkg/verify` (exhaustive BFS safety, SCC fair liveness,
and `verify.breaks` mutation gates) plus `std.sim` (`SimFs`,
`sim_fs_cut_sweep`, `SimNet`, and `NetFaults`).

Nothing in `Cargo.toml`, `crates/`, `scripts/`, or `.github/` depends on this
directory; `cargo build` stays 100% Blood-optional and nothing here ships in
Isocast binaries. All library modules declare `caps: []`.

## Run

Requires `blood` `0.0.21` (with its sibling `std-store`) and Clang 16+.

```sh
cd blood/verify
./fetch-verify.sh                                        # stages pkg/verify (~430 KB, SHA-256 pinned)
blood check models
blood lint models
blood test --engine native --release --show-output models
```

To stage `pkg/verify` offline from a local `anomalyco/blood` `v0.0.21`
(`37743b769c9addf5c6ed0357caede6d6e8979992`) checkout:

```sh
./fetch-verify.sh --from /path/to/blood
```

To run a single test file or bypass cached test verdicts:

```sh
blood test --engine native --release --show-output models/cover_tests.blood
BLOOD_NO_VERDICT_CACHE=1 blood test --engine native --release --show-output models
```

### Why `fetch-verify.sh` instead of `blood pkg`

`blood` `0.0.21` bundles `std.sim` in `std-store` but does not bundle
`pkg/verify`. Using `Dep { name: "verify", source: .Blood }` requires running
`blood pkg lock`, which rejects the global `--db` flag and creates a bare
partial clone of the full compiler repository. `fetch-verify.sh` downloads only
the 19 non-test `pkg/verify/*.blood` files plus `LICENSE` (430,813 bytes total,
MIT) at commit `37743b769c9addf5c6ed0357caede6d6e8979992` into the gitignored
`pkg/verify/` folder and verifies every file against `pkg-verify.sha256`.

## Models (against `main` `57417df8`)

Every model encodes both the `57417df8` behavior (asserted caught via
`verify.breaks`, with every safety trace replayed from `init` to confirm the
violation) and the fixed design (asserted `Proof.Proved`, never `Bounded`).

| # | Model file(s) | Mirrors Rust source | Findings / properties |
|---|---|---|---|
| 1a | `models/cover.blood` | `crates/isocast-engine/src/cover.rs:60-95, 206-214` | E14-02: mic unmuted while covered, orphan/inverted span, `muted_at == NEVER` window, `last_mute()` regression; fixed leaf mutex + `mute_gen` + ordered stores |
| 1b | `models/cover_daemon.blood` | `crates/isocast-daemon/src/cover.rs:264-422` | D04-09: gate reopen, inverted `Toggle`, false `shown_after_ms` on mute-upgrade, and unlocked `pending_on` TOCTOU; fixed atomic `pending_on` + `times()` check |
| 2a | `models/pressure_flap.blood` | `crates/isocast-engine/src/record/pressure.rs:207-260` | E13-02: rising-edge cooldown bypass, per-guard `adjusted`, exact 60 fps `3/4` collapse (`iso@8=99`, `iso@22=0`, `vert@30=0`), program-first `VERTICAL_SHARE` |
| 2b | `models/pressure_stale.blood` | `pressure.rs:156-205`, `record/file.rs:524-530`, `platform-macos/src/crash_safe/mod.rs:254-371, 741-761` | E13-01 / #386: silent, audio-only, and refused-vertical stale pressure (SCC fair liveness `LeadsTo(Quiesced, Recovered)`) |
| 2c | `models/governor.blood` | `crates/isocast-engine/src/governor.rs:819-820, 988-1007, 1256-1363` | E13-03: 1 burst (2 misses) ratcheting `60 -> 30 -> 15 -> 5 -> paused` in 4 steps, stray 1-frame 120 s backoff, recovery liveness |
| 3a | `models/record_timed.blood` | `record/{engine,pause,file}.rs` (`6387`, `6917`, `145-160`, `669-682`) | E07-01: timed-recording pause false commit abort, early truncation, silent video-only ISO loss across short pause/resume |
| 3b | `models/record_commit.blood` | `record/engine.rs:6846-6947`, `record/file.rs:791-792` | E07-04: early ack on marker, lazy `crash_safe`, stopped ISO skipping `program`, `pause -> resume -> split` wrong take, redundant `fsync` |
| 4 | `models/shared_ring.blood` | `record/shared_frames.rs`, `isocast-client/src/shared.rs`, `daemon/src/main.rs:1060-1120` | E02-01: 100% spin when `in_flight == 3` (`slots = 4`), non-Windows withdrawn-offer bail, resize `retired` ring, Cover hold, no double-write |
| 5 | `models/on_air.blood` | `crates/isocast-daemon/src/on_air.rs:24, 87-92, 153-234` | D01-17: write-fail & pre-draw `SETTLED` crash loops, stale `kept` cache (liveness), leftover `.partial`, never auto-records/goes-live |
| 6a | `models/file_kept.blood` | `crates/isocast-mux/src/file/kept.rs:40-272, 310-363` | E12-02 & E12-03: `ENOSPC` storm/backoff, `fclonefileat` errno, `Drop` leak, mid-copy re-delete, `EINTR`, exFAT `nlink == 1`, unsynced swap (+ `SimFs`) |
| 6b | `models/isw2_mux.blood` | `platform-macos/src/crash_safe/mp4.rs`, `isocast-mux/src/mp4.rs` | M03-02 & E12-07: `isoc` double-crash torn `mdat`, partial/malformed `moof`, missing pre-patch sync; `isw2` SHA-256 `icmt`, `'!'` seal, `isfn`, and 3-sector `mdat`/`icmt` barrier under `sim_fs_cut_sweep` |
| 7a | `models/rtmp_queue.blood` | `crates/isocast-engine/src/stream/queue.rs:28-30, 145-253` | E11-17: `HARD_LIMIT` orphan P-frame, post-drop `peak` collapse, `restart()` stale state (+ `SimNet` `NetFaults`) |
| 7b | `models/rtmp_reconnect.blood` | `stream/mod.rs:62-75, 1122-1280`, `stream/rtmp.rs:28` | E11-07: `STABLE == WRITE_TIMEOUT` blackhole loop (safety + liveness), sticky `unreachable`, post-publish `BadName` (+ `SimNet` partition) |
| 7c | `models/rtmp_vod.blood` | `stream/mod.rs:365-383, 806-835, 1322-1342` | E11-09: `vod_outputs` startup race latching `Vod::EncodeFailed` and dropping track 1 header |
| 8 | `models/gpu_gen.blood` | `isocast-surfaces/src/generation.rs`, `platform-windows/src/convert.rs:684-698` | X02-22 & W04-01/W01-07: early `take` drop, `publish` order, pre-submit/TDR quarantine (safety + liveness), stale frame, late repeat-loss |

## Key Design Notes Surfaced by Checking

1. **D04-09 `pending_on` must be checked inside `Cover`'s leaf mutex.** Checking
   `if pending_on.load() == 0 { gate.off() }` outside the lock still reopens
   the gate in 5 steps (`c0:On -> c1:Off -> c1:lock+apply -> c0:pre_shut -> c1:gate_off`).
2. **E13-02 needs separate `last_cut` and `last_rec` timestamps.** Sharing one
   cooldown timestamp lets a healthy `set(false)` recovery suppress an immediate
   `set(true)` cut for 100 ms; also skip resetting `last_rec` when shares are
   already at `1000`.
3. **E12-07 `isw2` needs an ordering barrier before `icmt` for power-loss safety.**
   Because `icmt` hashes `moof` and not `mdat`, a 3-sector fragment without
   `SyncMode.Ordered` between `mdat` and `icmt` fails `sim_fs_cut_sweep` at cut
   edge `(5, before=false)` and admits a zero-filled middle `mdat` sector in
   3/128 `SimFs` crash seeds; adding `SyncMode.Ordered` passes 336/336 cut-sweep
   checks and 0/128 crash seeds.
4. **E11-09 needs `VodAudio::NotReady` in addition to `vod_from`.** Audio mixed
   on a shared hub in the same tick as `StartStream` can carry `ts == vod_from`
   with `want_vod == false`; `NotReady` prevents latching `EncodeFailed`.

## Blood `0.0.21` Notes

- `blood --db DIR` is rejected by `guide` and `pkg` (neither opens a store),
  even though `blood --help` lists `--db` under global flags.
- Providing a user `layer` with `needs { std.sys.Fs }` (such as
  `std.sim.CutSweepTarget`) requires `.Fs` in `test_caps` even when wired
  exclusively to in-memory `std.sys.SimFs` (including nested `provide`). Direct
  `provide { SimDisk, SimFs }` and `SimNet` do not require `.Fs` or `.Net`.
- A generic parameter bounded by `std.Copy` still triggers `convention_mismatch`
  when passed to a `move` parameter (`verify.spec`); bound `std.Clone` and pass
  `m.clone()` instead.
- `Space.get_cloned` required explicit `<S, A, C>` type arguments on a value
  returned from a generic helper.
- `lint[assertless_test]` did not recognize a cross-file helper declaring
  `needs { std.test.Asserts }` (while accepting the same helper in the same
  file).
