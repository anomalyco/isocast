"use strict";
// Isocast's chat page (crates/isocast-engine/src/chat.rs builds it). It reads
// a channel's chat from Twitch's servers anonymously, keeps the newest
// messages in memory, and draws the ones that fit. Everything a message holds
// is untrusted: it only ever becomes text nodes, colours that match a pattern
// and emote pictures whose ids match one.
//
// It tells the engine, as text: `paint MS` (what is drawn changes for the
// next MS milliseconds: take pictures), `ready` (joined), `warn TEXT` (still
// trying; empty once it works) and `fail TEXT` (it can't work).

// ---------------------------------------------------------------- Messages

const ESCAPES = { ":": ";", s: " ", "\\": "\\", r: "\r", n: "\n" };

/** An IRC line: its tags, who sent it, the command and its parameters. */
function parse(line) {
  const out = { tags: Object.create(null), nick: "", command: "", params: [] };
  let rest = line;
  if (rest.startsWith("@")) {
    const end = rest.indexOf(" ");
    if (end < 0) return out;
    for (const tag of rest.slice(1, end).split(";")) {
      const at = tag.indexOf("=");
      const name = at < 0 ? tag : tag.slice(0, at);
      const value = at < 0 ? "" : tag.slice(at + 1);
      out.tags[name] = value.replace(/\\(.?)/g, (_, c) => ESCAPES[c] ?? c);
    }
    rest = rest.slice(end + 1).trimStart();
  }
  if (rest.startsWith(":")) {
    const end = rest.indexOf(" ");
    if (end < 0) return out;
    out.nick = rest.slice(1, end).split("!")[0];
    rest = rest.slice(end + 1).trimStart();
  }
  const trailing = rest.indexOf(" :");
  const words = (trailing < 0 ? rest : rest.slice(0, trailing)).split(" ").filter(Boolean);
  out.command = (words.shift() ?? "").toUpperCase();
  out.params = words;
  if (trailing >= 0) out.params.push(rest.slice(trailing + 2));
  return out;
}

/** Text without control characters, characters that reorder what is around
 * them, or piles of combining marks that would run over other messages. */
function clean(text) {
  return text
    .replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069\ufeff]/g, "")
    .replace(/(\p{M}{4})\p{M}+/gu, "$1");
}

/** A message's text split into words and emotes. The tag gives each emote's
 * place in code points: `ID:FROM-TO,FROM-TO/ID:FROM-TO`. */
function split(text, tag) {
  const points = Array.from(text);
  const emotes = [];
  for (const entry of (tag ?? "").split("/")) {
    const at = entry.indexOf(":");
    const id = entry.slice(0, at);
    if (at < 1 || !/^[A-Za-z0-9_-]{1,100}$/.test(id)) continue;
    for (const place of entry.slice(at + 1).split(",")) {
      const [, from, to] = /^(\d{1,4})-(\d{1,4})$/.exec(place) ?? [];
      if (from !== undefined && +from <= +to && +to < points.length) {
        emotes.push({ id, from: +from, to: +to });
      }
    }
  }
  emotes.sort((a, b) => a.from - b.from);
  const parts = [];
  let at = 0;
  const words = (to) => {
    const text = clean(points.slice(at, to).join(""));
    if (text) parts.push({ text });
  };
  for (const { id, from, to } of emotes) {
    if (from < at) continue;
    words(from);
    parts.push({ emote: id, text: clean(points.slice(from, to + 1).join("")) });
    at = to + 1;
  }
  words(points.length);
  return parts;
}

/** Colours for people who never chose one. */
const COLORS = ["#ff7f7f", "#ffb86b", "#f2d55c", "#8fdc7a", "#5fd6c4", "#7cb8ff", "#b9a3ff", "#ff94cf"];

function luminance([r, g, b]) {
  const line = (c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
  return 0.2126 * line(r) + 0.7152 * line(g) + 0.0722 * line(b);
}

/** A name's colour, lightened until it reads on a dark picture. */
function readable(color, key) {
  let hex = /^#[0-9a-fA-F]{6}$/.test(color ?? "") ? color : null;
  if (!hex) {
    let hash = 0;
    for (const c of key) hash = (hash * 31 + c.codePointAt(0)) >>> 0;
    hex = COLORS[hash % COLORS.length];
  }
  let rgb = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255);
  while (luminance(rgb) < 0.26) rgb = rgb.map((c) => c + (1 - c) * 0.08);
  return "#" + rgb.map((c) => Math.round(c * 255).toString(16).padStart(2, "0")).join("");
}

/** The newest messages of a channel. `take` reads a line from the server and
 * says what it means for the connection and for what is shown. */
class Chat {
  constructor(settings) {
    this.settings = settings;
    this.messages = [];
    // Ids already seen, for the overlap while one connection takes over
    // from another.
    this.seen = [];
  }

  take(line) {
    const { tags, nick, command, params } = parse(line);
    switch (command) {
      case "PING":
        return { send: `PONG :${params[0] ?? ""}` };
      case "001":
        return { welcome: true };
      case "RECONNECT":
        return { move: true };
      case "NOTICE":
        if (tags["msg-id"] === "msg_channel_suspended") return { suspended: true };
        return {};
      case "ROOMSTATE":
        return { joined: params[0]?.toLowerCase() === `#${this.settings.channel}` };
      case "CLEARCHAT": {
        // A person's messages (a ban or timeout), or everyone's.
        const who = (params[1] ?? "").toLowerCase();
        const id = tags["target-user-id"];
        return this.remove((m) => (!who && !id) || m.login === who || (id && m.user === id));
      }
      case "CLEARMSG": {
        const id = tags["target-msg-id"];
        return this.remove((m) => id && m.id === id);
      }
      case "PRIVMSG":
      case "USERNOTICE":
        return this.add(tags, nick, command, params[1]);
      default:
        return {};
    }
  }

  remove(gone) {
    const before = this.messages.length;
    this.messages = this.messages.filter((m) => !gone(m));
    return { removed: this.messages.length !== before };
  }

  add(tags, nick, command, body) {
    // A USERNOTICE (a resubscription, an announcement) may have no message.
    if (!body) return {};
    const id = tags.id ?? "";
    if (id) {
      if (this.seen.includes(id)) return {};
      this.seen.push(id);
      if (this.seen.length > 400) this.seen.splice(0, 200);
    }
    const action = /^\u0001ACTION ([^\u0001]*)\u0001?$/.exec(body);
    const text = action ? action[1] : body;
    if (this.settings.hide_commands && /^![\p{L}\p{N}]/u.test(text)) return {};
    const login = (command === "PRIVMSG" ? nick : (tags.login ?? nick)).toLowerCase();
    const parts = split(text, tags.emotes);
    if (!parts.some((p) => p.emote || p.text.trim())) return {};
    this.messages.push({
      id,
      user: tags["user-id"] ?? "",
      login,
      name: Array.from(clean(tags["display-name"] || login)).slice(0, 40).join("").trim() || login,
      color: this.settings.name_colors ? readable(tags.color, login) : "",
      parts,
    });
    const most = this.settings.max_messages;
    if (this.messages.length > most) this.messages.splice(0, this.messages.length - most);
    return { added: true };
  }

  clear() {
    return this.remove(() => true);
  }
}

// ---------------------------------------------------------------- The page

/** Draws `chat` in `root`. New messages wait a moment for others, so a busy
 * chat is drawn a few times a second; removed ones go at once. */
class View {
  constructor(root, chat, post) {
    this.root = root;
    this.chat = chat;
    this.post = post;
    this.drawn = new Map();
    this.waiting = 0;
  }

  soon() {
    this.waiting ||= setTimeout(() => this.draw(), 100);
  }

  draw() {
    clearTimeout(this.waiting);
    this.waiting = 0;
    const now = new Set(this.chat.messages);
    for (const [message, element] of this.drawn) {
      if (!now.has(message)) {
        element.remove();
        this.drawn.delete(message);
      }
    }
    for (const message of now) {
      if (!this.drawn.has(message)) {
        const element = this.element(message);
        this.root.append(element);
        this.drawn.set(message, element);
      }
    }
    this.fit();
  }

  /** Show the newest messages that fit whole, always at least one. */
  fit() {
    const elements = [...this.drawn.values()];
    for (const element of elements) element.hidden = false;
    let room = this.root.clientHeight;
    let full = false;
    for (const element of elements.reverse()) {
      room -= element.offsetHeight;
      full ||= room < 0 && element !== elements[0];
      element.hidden = full;
    }
    // Nothing moves, so the next picture or two show it all.
    this.post("paint 40");
  }

  element(message) {
    const line = document.createElement("p");
    const name = document.createElement("b");
    name.textContent = message.name;
    if (message.color) name.style.color = message.color;
    line.append(name, " ");
    for (const part of message.parts) {
      line.append(part.emote ? this.emote(part) : part.text);
    }
    return line;
  }

  emote(part) {
    const image = document.createElement("img");
    image.alt = part.text;
    // A still picture, whether or not the emote moves: a moving one would
    // redraw the chat many times a second.
    const scale = this.chat.settings.text_size > 36 ? "3.0" : "2.0";
    image.src = `https://static-cdn.jtvnw.net/emoticons/v2/${part.emote}/static/dark/${scale}`;
    image.onload = () => this.fit();
    image.onerror = () => {
      image.replaceWith(part.text);
      this.fit();
    };
    return image;
  }
}

const SECOND = 1000;

/** Keeps `chat` connected to its channel, for as long as the page lives. */
class Connection {
  constructor(chat, view, post) {
    this.chat = chat;
    this.view = view;
    this.post = post;
    // The link in use, and one that is to take over.
    this.current = null;
    this.next = null;
    this.stale = 0;
    this.tries = 0;
    this.ever = false;
    this.over = false;
  }

  /** Open a link. The one there is (if any) carries on until this joins. */
  open() {
    const { socket: address, channel } = this.chat.settings;
    const socket = new WebSocket(address);
    const link = { socket, welcome: false, joined: false, heard: Date.now(), asked: false, timers: [] };
    const lost = () => this.lost(link);
    link.end = () => {
      link.timers.forEach(clearInterval);
      socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
      socket.close();
    };
    link.timers.push(
      // Not in the channel in time: there is no such channel if the server
      // answers but never lets this in, else the network is at fault.
      setTimeout(() => {
        if (link.joined) return;
        if (link.welcome && !this.ever) {
          this.fail(`Twitch has no channel named "${channel}" (or it is suspended)`);
        } else {
          lost();
        }
      }, 4.5 * SECOND),
      // A link that says nothing for a minute is asked, then given up on.
      setInterval(() => {
        const quiet = Date.now() - link.heard;
        if (quiet > 75 * SECOND) lost();
        else if (quiet > 60 * SECOND && !link.asked) {
          link.asked = true;
          socket.send("PING :isocast");
        }
      }, 5 * SECOND),
    );
    socket.onopen = () => {
      const guest = 10000 + Math.floor(Math.random() * 90000);
      socket.send("CAP REQ :twitch.tv/tags twitch.tv/commands");
      socket.send(`NICK justinfan${guest}`);
      socket.send(`JOIN #${channel}`);
    };
    socket.onclose = socket.onerror = lost;
    socket.onmessage = ({ data }) => {
      link.heard = Date.now();
      link.asked = false;
      for (const line of String(data).split("\r\n")) {
        if (line && !this.over) this.heard(link, this.chat.take(line));
      }
    };
    this.next = link;
  }

  heard(link, said) {
    if (said.send) link.socket.send(said.send);
    if (said.welcome) link.welcome = true;
    if (said.suspended) this.fail(`Twitch has suspended the channel "${this.chat.settings.channel}"`);
    if (said.joined && !link.joined) this.joined(link);
    // Twitch is about to close this link: another takes over first.
    if (said.move && link === this.current && this.next === null) this.open();
    if (said.removed) this.view.draw();
    if (said.added) this.view.soon();
  }

  joined(link) {
    link.joined = true;
    if (this.current) {
      this.current.end();
    } else if (this.ever) {
      // Nobody was listening for a while: messages deleted meanwhile can't
      // be told from the others, so none of the old ones stay.
      this.empty();
    }
    clearTimeout(this.stale);
    this.stale = 0;
    this.current = link;
    this.next = null;
    this.tries = 0;
    this.ever = true;
    this.post("warn ");
    this.post("ready");
  }

  lost(link) {
    if (this.over || (link !== this.current && link !== this.next)) return;
    link.end();
    if (link === this.current) this.current = null;
    else this.next = null;
    // The other of the two still runs, or is on its way.
    if (this.current || this.next) return;
    // Out of touch for long, nothing moderators remove would go.
    this.stale ||= setTimeout(() => this.empty(), 30 * SECOND);
    this.post("warn Twitch's chat can't be reached; trying again");
    const wait = Math.min(30, 2 ** this.tries) * (0.75 + Math.random() / 2);
    this.tries += 1;
    setTimeout(() => {
      if (!this.over && !this.current && !this.next) this.open();
    }, wait * SECOND);
  }

  fail(why) {
    this.over = true;
    this.current?.end();
    this.next?.end();
    this.empty();
    this.post(`fail ${why}`);
  }

  empty() {
    if (this.chat.clear().removed) this.view.draw();
  }
}

if (typeof document !== "undefined") {
  const settings = JSON.parse(document.getElementById("settings").textContent);
  const page = window.webkit?.messageHandlers?.isocastPage ?? window.chrome?.webview;
  const post = (text) => page?.postMessage(text);
  const root = document.getElementById("chat");
  root.style.fontSize = `${settings.text_size}px`;
  root.style.textAlign = settings.align;
  const chat = new Chat(settings);
  new Connection(chat, new View(root, chat, post), post).open();
  post("paint 500");
}