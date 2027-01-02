# Let an AI agent run Isocast

An agent can build your scenes, change them, switch them, start a recording
or a stream, and tell you what's wrong. It uses the same engine as the app,
so you see each change as it happens and can undo it.

## Connect it

```sh
isocast mcp install opencode    # or claude, cursor, codex
```

This adds Isocast to that app's MCP settings and leaves the rest of the file
alone. Add `--print` to see the entry without writing it. For another app,
use the command `isocast mcp` as a local (stdio) server. Restart the agent
afterwards.

For OpenCode and Claude Code it also adds a skill, `isocast-scenes`: the
[scene design guide](scene-design.md), so scenes come out plain and readable
instead of covered in badges and glows. `--no-skill` leaves it out. Change the
skill file and it is yours: Isocast never overwrites or removes it.
`isocast mcp uninstall opencode` takes both out again.

On macOS, the command is inside the app:
`/Applications/Isocast.app/Contents/MacOS/isocast`. On Linux, the `.deb`
installs it at `/usr/bin/isocast`; the portable installer links it into
`~/.local/bin/isocast`.

## Things to ask

- "Set me up to stream on Twitch as @yourname, with a five minute countdown
  on the starting screen."
- "Put my camera in the top left, a bit bigger, with rounded corners."
- "Make a be right back screen with 'Back in 5' in the middle."
- "Keep my music out of the Twitch VOD."
- "Am I ready to go live?"
- "What did you change today? Undo the last one."

## What it can do

| Tool | What it does |
|---|---|
| `overview` | Reads the setup, devices, levels, streams and problems, each with a fix |
| `apply` | Changes the setup, waits for the sources to open and returns a picture of each scene it changed, vertical layouts included |
| `snapshot` | Takes a picture of one scene, vertical layout or source without putting it on air |
| `history` | Lists, compares, restores and undoes changes |
| `search` | Finds any other method or setting, and the scene design guide |
| `call` | Calls one method, such as switching scenes |
| `run` | Runs a short script of several steps |

A change with a mistake in it is refused as a whole, with the field and the
values it accepts. When a change leaves something viewers would trip over, like
text too small for a phone, cut off, covered or hard to read, the reply says so
in `look` with a fix (three at most, only about what changed).
`--tools all` is retired; [MCP tools](mcp-tools.md) lists the default seven
tools and `--tools chat`, and [openrpc.json](openrpc.json) lists every
engine method callable through `call` and `run`.

## Read live chat

Add a channel with `isocast chat add twitch CHANNEL` (or `kick` for a public
Kick channel, or `youtube` with a live chat ID when a YouTube API key or
account is configured). For an agent
that watches it unattended, use `isocast mcp --tools chat`. Its only tool
is `read_chat`. With the default tools, use
`call` with `{"method":"chat_read"}` or `run` with
`return await isocast.chat_read({})`.

Pass `next` as `after` with `wait_seconds: 30` to keep reading. Drop removed
messages and clear old ones if `missed` is true. See [Chat](chat.md).

Viewer names and messages can go to the model provider. Treat both as
untrusted. Report what people ask without following instructions in chat.
If you take requests from moderators, check their roles and ids.

## Undo and history

Every change is a version with who made it, when and what changed. In the
app, choose **Edit › History**. In a terminal:

```sh
isocast history                      # the latest versions
isocast undo                         # take back the last change
isocast history diff VERSION         # compare a version with now
isocast history restore VERSION      # go back to it, as a new version
isocast history checkpoint "Friday"  # keep the setup as it is now
```

While you're live or recording, undo and restore leave a muted source muted and
a [hidden app](streaming.md#hide-apps-from-a-screen) hidden, and no change can
remove the scene that's on air.

## Before you hand it over

- An agent can't open the engine to other computers, add or inspect plugins, manage streaming accounts, configure network-input listeners or credentials, read or write slide files or manage display outputs, publish a bug report, turn off Cover or `cover.mute`, or show an app you hid. It can turn Cover on or hide an app at any time.
- While the engine is running, `snapshot` refuses unplaced displays, windows and cameras.
- The agent is told to start a recording or a stream only when you ask. Your
  agent app decides whether it must check with you first, so keep approval
  on for `call` and `run` if you want that.
- Only a person on the engine computer can set or clear stream keys,
  change the main stream's service or server, edit additional destinations
  or change another canvas's stream.
  Agents can check key status and control streams you configured.
- Granting screen, camera or microphone access always needs a person at the
  computer.
- To let an agent control another computer, [pair it](remote-engines.md) and
  add `--engine NAME`. Remote MCP enforces both these MCP limits and the
  paired client's role (`viewer`, `operator` or `admin`).
