# The advisor

The advisor inspects your live setup, hardware, storage, measured upload speed
and runtime metrics, and reports findings with short, plain explanations. Each
offered fix is computed and validated by the engine against settings it
actually supports; findings without a safe automatic fix appear as advice with
no button.

`isocast doctor` reports the same findings except optional suggestions.
Diagnostic-only findings (such as frame pacing) are hidden by default.

## Using it

In the app, open the **Advisor** dock (add it with **View › Edit Layout** if
hidden) to review findings, click a named fix button (for
example **Add limiter**), undo the latest fix, or dismiss a finding for the
current scene collection.

From the CLI (or MCP `call`):

```sh
isocast call advice_list '{}'
isocast call advice_list '{"suggestions":true,"include_dismissed":true}'
isocast call advice_apply '{"key":"audio.missing_limiter@program","option":0,"revision":12}'
isocast call advice_undo '{"revision":13}'
isocast call advice_dismiss '{"key":"audio.missing_limiter@program"}'
isocast call advice_restore '{"key":"audio.missing_limiter@program"}'
isocast call advice_restore '{"all":true}'
```

- `advice_apply` recomputes the fix from live state and records it in setup
  history; up to 20 applied fixes are kept in the undo stack.
- Dismissals are saved per scene collection (up to 256 entries).
- Watchers receive `advice_changed` when findings or dismissals change.

## Related settings

Three optional setup settings back common advisor fixes and can also be set
directly:

| Field | Values | Effect |
|---|---|---|
| `audio.limiter_db` | `-60` to `0` (dBFS) | Peak limiter on the main audio mix |
| `recording.split_bytes` | `0` (off), or `>= 67108864` (64 MiB) | Automatically split a recording when the combined size of all files in the take reaches this limit, at least 30 seconds apart |
| `inhibit_sleep` | `true` (default) or `false` | Prevent idle sleep while recording, streaming or running active outputs |

For encoder benchmarking, machine calibration and the opt-in `[governor]`
automatic quality setting, see [self-tuning.md](self-tuning.md) and
[recording.md](recording.md).

## Permissions and limits

- Only a person on the engine computer can apply fixes that add a microphone
  to the mix, unmute one, or change a projector policy. No other fix or undo
  can make an inaudible audio source audible, and advisor fixes cannot turn
  `cover.mute` off.
- Remote callers need the `admin` role to apply or undo fixes; plugins need the
  `apply` scope.
- `audio.limiter_db` does not cover stinger audio, ISO tracks or local
  monitoring.
- `recording.split_bytes` counts the combined size of every file in the take,
  not each file alone.
- Left-only mono input and clipping on an audio bus are not detected, and
  battery state is not read on macOS.
