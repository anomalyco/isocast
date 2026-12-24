# `blood/plugins/deck` — `deck-blood` (Blood v0.0.21)

Native, single-threaded, `libSystem.B.dylib`-only replacement for
`examples/plugins/deck/deck.py`, built on `blood/sdk` (`isocast_sdk`).

Serves the same Stream Deck-style page on `127.0.0.1:7650` (falling back to an
ephemeral port `0` when `7650` is busy) with a button per scene plus Record,
Marker, and Split, using the exact same `permissions.methods` grant in
`isocast-plugin.toml` (`get`, `status`, `watch`, `switch_scene`, `marker`,
`split`, `start`, `stop`).

## Differences from `deck.py`

- One `std.sys.Poll` (kqueue/epoll) loop multiplexes the HTTP listener, HTTP
  clients, and the filtered `watch` socket — zero background threads, zero
  mutexes, and `0` idle wakeups/s (Python's `serve_forever()` polls every
  0.5 s).
- Strict HTTP/1.0 and HTTP/1.1 framing: 16 KiB header cap, 64 KiB body cap,
  64-client cap, 10 s per-request timeout (only armed while a client is open),
  duplicate `Host`/`Content-Length` and `Transfer-Encoding` rejection, and
  `std.SecureMap` duplicate-key rejection on `POST /press` JSON.
- Same DNS-rebinding `Host` check (`127.0.0.1:<port>`, `localhost:<port>`),
  `X-Deck: 1` header check on `POST`, `getppid() == 1` orphan exit, and
  0.5 s → 5 s exponential reconnect backoff.
- Optional `--port N` flag (default `7650`, fallback `0`).

## Build and install

```sh
BLOOD=blood ./blood/plugins/deck/build.sh all
isocast plugin add blood/plugins/deck/out/plugin --allow
```

Note: Isocast's manifest filename is `isocast-plugin.toml` (`docs/plugins.md`,
`isocast_protocol::plugin::MANIFEST`). The plugin id is `deck-blood` so it can
be installed alongside `examples/plugins/deck` (`deck`).
