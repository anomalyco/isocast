# Network inputs and phone streaming

Isocast receives live video and audio over the network from four source kinds:
`whip` (phone browsers and WebRTC senders), `srt` (including SRTLA2 bonding),
`rtmp` (listen or pull, including RTMPS) and `rtsp` (pull over TCP, including
RTSPS). All four can be placed in scenes, recorded as ISO files, and paired
with automatic scene failover.

Credentials and passphrases never live in the setup file; they are stored in
the secret store. Adding or configuring network inputs and their credentials
requires a person on the engine computer.

## Phone browser (WHIP)

In the app, open **View › Search…** (`Cmd+K` / `Ctrl+K`), choose **Connect
accounts, phones and remotes**, and switch to **Phone & IRL** (or open
**Tools › Accounts…** and switch to **Phone & IRL**) to start the local HTTPS WHIP
listener and scan its QR code from a phone on the same network. The listener
serves a camera page and accepts H.264 video and Opus audio (up to 3 enabled
`whip` sources per setup).

From the CLI, call the engine methods directly:

```sh
isocast call whip_listen_enable '{"bind":"0.0.0.0","port":8443,"source":"phone","issue_token":true}'
isocast call whip_listen_token '{"source":"phone","ttl_seconds":300}'
isocast call whip_listen_disable '{}'
```

- Default port is `8443`; default bind is `127.0.0.1`. Pass `cert_file` and
  `key_file` to use a trusted certificate, otherwise Isocast generates a
  self-signed certificate (the phone warns once).
- Publish tokens are single-use and expire after 300 seconds (5 minutes) by
  default. A local `isocast call` prints the newly issued `token` (and the
  matching `capture_url` and `capture_urls`) once. Pass `{"revoke": true}` to
  `whip_listen_token` to revoke the active token.
- The listener starts off after every engine restart.
- On Windows N and KN editions, Opus decoding needs the Media Feature Pack.

## SRT and SRTLA2 bonding

Add an `srt` source (at most one enabled per setup) with a bare IPv4 or IPv6
literal in `url` (hostnames are not accepted; `latency` is `0`–`4000` ms):

```toml
[[sources]]
id = "irl"
kind = "srt"
url = "srt://0.0.0.0:9000?mode=listener&latency=120"
bonding = "backup"     # "none" (default), "backup", or "broadcast" (listener only)
encrypted = true       # require a stored passphrase (listener only)
audio_source = "own"   # "own" (default), "none", or another audio source id
```

Store or clear the listener passphrase (10–79 bytes) with `srt_key_set` and
`srt_key_clear`. `isocast call` refuses credentials in command-line arguments,
so pipe the JSON on stdin with `-`:

```sh
printf '%s\n' '{"source":"irl","passphrase":"...","pbkeylen":16}' | isocast call srt_key_set -
isocast call srt_key_clear '{"source":"irl"}'
```

A source with `encrypted = true` stays closed if its passphrase is missing or
unreadable instead of accepting an unencrypted stream. All three platforms
decode H.264 and AAC from SRT; macOS also decodes HEVC.

## RTMP and RTSP

Up to 4 `rtmp` and `rtsp` sources can be enabled at once (combined). `rtmp`
either listens for one publisher or pulls from an `rtmp://` or `rtmps://` URL;
`rtsp` pulls from an `rtsp://` or `rtsps://` URL over TCP.

```toml
[[sources]]
id = "cam-rtmp"
kind = "rtmp"
mode = "listen"        # default "pull" when url is set, else "listen"
bind = "127.0.0.1"
port = 1935
app = "live"
stale_ms = 3000        # 250..60000

[[sources]]
id = "cam-rtsp"
kind = "rtsp"
url = "rtsp://192.0.2.10:554/stream1"
transport = "tcp"
allow_md5 = false      # set true only for legacy MD5 HTTP Digest cameras
```

Store or generate credentials (tied to the collection, host and port):

```sh
isocast call source_credential_set '{"source":"cam-rtmp","generate":true}'
printf '%s\n' '{"source":"cam-rtsp","username":"cam","password":"..."}' | isocast call source_credential_set -
isocast call source_credential_clear '{"source":"cam-rtsp"}'
```

With `"generate": true` on an RTMP listener, a local `isocast call` prints
the new `stream_key` once; it is not returned again. An RTMP listener stays
closed until a stream key is set. Pull connections retry
with backoff from 500 ms up to 30 s. All three platforms decode H.264 and AAC,
plus G.711 (PCMU/PCMA) over RTSP; macOS also decodes HEVC.

## Health and automatic failover

Inspect live link health, failover state and the WHIP listener with:

```sh
isocast call ingest_status '{}'
isocast call netsrc_status '{}'
```

Health is based on **decoded media**, not raw packet arrival. A video-carrying
input stays healthy only while new video frames decode; an audio-only input
stays healthy only while `audio_source = "own"` and audio decodes.

Add up to 16 `failover_rules` in the setup to switch scenes when an input
degrades or goes offline, and return when it recovers:

```toml
[[failover_rules]]
source = "irl"
enabled = true
live = "live"
fallback = "brb"
degraded = "brb"
offline = "brb"
max_stale_ms = 3000
trip_hold_ms = 1000
recover_hold_ms = 2000
auto_return = true
```

Failover arms only after the input has been healthy. A manual scene switch
suspends it until the input is healthy on the live scene again. See the
[setup reference](setup-reference.md) for every `FailoverRule` field (including
`min_bitrate_kbps`, `max_loss_ppm`, `min_dwell_ms` and `offline_hold_ms`).

## Cover and limits

- Turning Cover on drops buffered media and pauses failover staleness; decoding
  resumes at the next keyframe after uncovering. RTMP/RTSP pull sources
  disconnect during Cover and reconnect afterwards. RTMP listeners normally
  keep their publisher connected on macOS and Linux, and disconnect and
  re-listen on Windows. `rtmp` and `rtsp` sources cannot be placed in a Cover
  scene.
- RTSP supports TCP only; RTMP `listen` mode does not terminate TLS (use a
  local proxy or `pull` with `rtmps://`).
- Linux does not decode HEVC on network inputs. Opus, FLAC and AV1 over RTMP
  are ignored.
- SRTLA2 and RTMP listeners cap concurrent pending handshakes (8 total, 6
  non-loopback, 2 per non-loopback IPv4 or IPv6 `/64`, 4 loopback) so one
  address cannot occupy every slot.
- SRT ingest and output require bare IP literals, not hostnames.
- Unsized network-input ISO files use the decoded frame size if a frame has
  already arrived when recording starts; otherwise they use the canvas size
  without delaying `start`.
- Adding, removing or changing the connection settings of `whip`, `srt`,
  `rtmp` or `rtsp` sources is refused while recording or streaming (name,
  filters, audio, `audio_source` and SRT `bonding` can still change live).
