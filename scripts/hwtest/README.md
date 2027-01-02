# Try Isocast edge

Run this in a writable directory. Allow about five minutes, a few GB of
free disk and sustained CPU/GPU use. The kit tests an unreleased build from
`main`. Close other GPU-heavy work first if you want comparable numbers.

**Apple Silicon (macOS 14.4+) or Linux (x86_64/aarch64):**

```sh
curl -fsSL https://github.com/anomalyco/isocast/releases/download/edge/hwtest.sh | sh
```

**Windows x64 (Windows PowerShell 5.1 or PowerShell 7):**

```powershell
irm https://github.com/anomalyco/isocast/releases/download/edge/hwtest.ps1 | iex
```

The launchers verify the archive against a pinned SHA-256 before extraction.
Running a downloaded script trusts the publisher. You can read the script
first. The only file left by default is `isocast-hwtest.md` in your current
directory (replaced on rerun). Review it, then paste it into the issue.
Nothing is uploaded. Keep the first line and full commit: `edge` moves.

## What runs

Each check gets a fresh temporary home, socket or pipe, setup, file-based
secret store, cache, logs and recording folder. The kit starts its own
daemon and stops it on exit or Ctrl-C. It skips startup device discovery.
Only `--devices` enables the requested live inputs. No installed settings are needed.

| `--only` value | Evidence |
| --- | --- |
| `doctor`, `encoders` | Preflight counts and format options. Supported formats are tested by opening actual encoders. |
| `h264`, `hevc`, `hevc10` | Pattern and tone at 1080p60 or 4K30 for Main10, selected backend, process CPU sample, frames, drops and validated movie. |
| `prores` | macOS: five short 1080p30 takes (422 Proxy, LT, 422, HQ and 4444), summarized in one row. |
| `composite`, `snapshot`, `cover` | Layers, color correction, sharpening, text and a fade; decoded PNG pixel checks; a cut to black and back. |
| `iso`, `audio`, `controls` | Program and two separate video files; two tones mixed to one track with start/end A/V clock drift; pause, resume and two split takes. |
| `replay`, `stream` | Inspect a saved replay. Send synthetic video and audio to the kit's SRT receiver on loopback and count demuxed units. |
| `recovery`, `media` | Kill only the private daemon after committed fragments, restart and inspect the recovered movie. Check that the bundled clip advances. |
| `vaapi` | Linux only, direct VA-API probe when a render node exists. |
| `screen`, `camera`, `mic` | Require `--devices`. Brief live input checks, no recording or snapshots. |

The first line counts passes over attempted checks. Skips are separate.
Software encoding is labeled. CPU is a sample of daemon use across all
cores. Dropped frames are evidence to compare between machines; a valid take
that drops 10% or more of its frames is marked `SLOW` instead of `PASS`,
without counting as a failure. Movie inspection checks
the container and sample tables. A/V drift compares track clocks. Device
checks report received frame size and approximate capture rate, or the
active input channel count and sample rate.

Linux needs a Vulkan implementation and normal runtime libraries; clip
playback uses the system GStreamer plugins. If no local H.264 provider is available,
the kit can fetch Cisco's pinned OpenH264 2.6.0 binary into temporary storage
and verify both the compressed and extracted hashes. This needs `curl`,
`bzip2` and `sha256sum`. OpenH264 Video Codec provided by Cisco Systems, Inc.
See [Cisco's license](https://github.com/anomalyco/isocast/blob/main/packaging/linux/CISCO_H264_LICENSE.txt). Use
`--no-cisco` to skip that download. No codec is installed.

## Reproduce a failure

```sh
curl -fsSL https://github.com/anomalyco/isocast/releases/download/edge/hwtest.sh | sh -s -- --keep --only controls
```

```powershell
& ([scriptblock]::Create((irm https://github.com/anomalyco/isocast/releases/download/edge/hwtest.ps1))) --keep --only controls
```

1. Read the failed row and scrubbed diagnostics. Exit status is nonzero on
   failure (check `$LASTEXITCODE` in interactive PowerShell). `--only NAME` runs one check. `--quick` reduces resolution and
   duration for triage; confirm with the normal workload.
2. `--keep` leaves the verified kit and prints two **local** commands. The
   first starts a separate isolated daemon for inspection (Ctrl-C or ten
   minutes to stop). The second repeats a check in a fresh instance of the
   same revision. They run independently. In a second terminal, the kept
   `isocast-ctl` accepts `--no-start --socket PATH --json call status` with
   the socket printed by the first command. Never use an unqualified CLI.
3. Compare the same check and revision across machines. Share only the
   reviewed Markdown. Remove the printed temporary kit directory when done.
   Captures, scratch data and raw logs are discarded even with `--keep`.

`--devices` is a separate opt-in. It can trigger OS permission prompts.
Use it only with the person's explicit consent, including with `--only`.
A missing permission is a skip. Never put captured content, paths, private
logs, device names or the local reproduction commands in an issue.

**For agents:** use the commands above unchanged except for flags. No sudo,
system changes, installed profiles, real streams, external destinations,
camera or microphone access by default. Never disable hash checks or run
a different build to make a failure disappear. An isolated test failure
is useful evidence; preserve it before rerunning.

## Maintaining edge

`hwtest.yml` builds successful Blood revisions on `main` and runs directly
on `main` pushes that touch the kit or its workflow. Manual dispatch
on another branch builds and smokes the kits without publishing. The kit
builder is for CI and maintainers only. After building `isocastd`, `ctl` and
`take-qa` with `ISOCAST_BUILD_COMMIT` set to the full revision, run:

```sh
python3 scripts/hwtest/kit.py pack kits --bin "$dist" --blood scripts/b --licenses "$toolchain"
python3 scripts/hwtest/kit.py smoke kits
```

Use an empty `kits` directory and the pinned Blood toolchain root. Linux also
requires `ISOCAST_PACKAGED_BUILD=1`, `isocast-media` and `vaapi-smoke`. On
Windows use `python` and pass the path to `blood.exe`. Smoke serves only the
kit and launcher on a temporary loopback port and checks the saved report.
It needs no physical GPU. `render` expects the four archives for one commit;
it writes both launchers with the public download URLs and full hashes.
The release notes and the report identify the tested commit. The permanent
`edge` tag points to the first publication.
