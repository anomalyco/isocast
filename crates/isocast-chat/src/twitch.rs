//! Twitch IRC over WebSocket. No server line or error text goes to diagnostics.

use chrono::{DateTime, SecondsFormat, Utc};
use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{DefaultIgnorableCodePoint, GeneralCategory},
};
use isocast_protocol::chat::{Author, Item, Message, Part, Removed, Reply};

pub const MAX_LINE: usize = 16 * 1024;

pub enum Command<'a> {
    Ping(&'a str),
    Reconnect,
    Joined(&'a str),
    Suspended(&'a str),
    Entry(&'a str, Item),
}

/// Borrow the tag list. Only decode the few fields we use.
struct Tags<'a>(&'a str);

impl<'a> Tags<'a> {
    fn get(&self, key: &str) -> &'a str {
        self.0
            .split(';')
            .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or("")
    }

    fn text(&self, key: &str, limit: usize) -> String {
        let mut chars = self.get(key).chars();
        let mut value = String::new();
        while let Some(c) = chars.next() {
            value.push(if c == '\\' {
                match chars.next() {
                    Some('s') => ' ',
                    Some(':') => ';',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some(c) => c,
                    None => break,
                }
            } else {
                c
            });
        }
        clean(&value, limit, None)
    }
}

fn id(s: &str) -> Option<&str> {
    (!s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(s)
}

pub fn parse(line: &str) -> Option<Command<'_>> {
    if line.len() > MAX_LINE {
        return None;
    }
    let (tags, rest) = match line.strip_prefix('@') {
        Some(tagged) => tagged.split_once(' ')?,
        None => ("", line),
    };
    let tags = Tags(tags);
    let (prefix, rest) = match rest.trim_start_matches(' ').strip_prefix(':') {
        Some(prefixed) => prefixed.split_once(' ')?,
        None => ("", rest),
    };
    let rest = rest.trim_start_matches(' ');
    let (command, args) = rest.split_once(' ').unwrap_or((rest, ""));
    let args = args.trim_start_matches(' ');
    match command {
        "PING" if args.len() <= 256 && !args.chars().any(char::is_control) => {
            return Some(Command::Ping(args));
        }
        "RECONNECT" => return Some(Command::Reconnect),
        _ => {}
    }
    let (room, text) = args.split_once(' ').unwrap_or((args, ""));
    let channel = id(room.strip_prefix('#')?)?;
    let text = text.trim_start_matches(' ');
    let text = text.strip_prefix(':').unwrap_or(text);
    let item = match command {
        "ROOMSTATE" => return Some(Command::Joined(channel)),
        "NOTICE" if tags.get("msg-id") == "msg_channel_suspended" => {
            return Some(Command::Suspended(channel));
        }
        "CLEARMSG" => Item::Removed(Removed {
            ids: vec![id(tags.get("target-msg-id"))?.into()],
            why: "deleted".into(),
            ..Default::default()
        }),
        "CLEARCHAT" => {
            let author = id(tags.get("target-user-id")).map(str::to_owned);
            // If we can't identify a ban, clear the channel rather than
            // keeping text that may have been deleted.
            let all = author.is_none();
            Item::Removed(Removed {
                author,
                all,
                why: if all { "cleared" } else { "user" }.into(),
                ..Default::default()
            })
        }
        "PRIVMSG" | "USERNOTICE" => {
            let nick = prefix.split('!').next().unwrap_or_default();
            let login = if command == "USERNOTICE" {
                tags.get("login")
            } else {
                nick
            };
            let notice = (command == "USERNOTICE")
                .then(|| tags.text("system-msg", 1000))
                .filter(|s| !s.is_empty());
            let body = text.strip_prefix("\u{1}ACTION ").unwrap_or(text);
            let (text, parts) = message_text(body, tags.get("emotes"));
            if text.trim().is_empty() && notice.is_none() {
                return None;
            }
            let sent = tags
                .get("tmi-sent-ts")
                .parse()
                .ok()
                .and_then(DateTime::from_timestamp_millis)
                .filter(|at| (0..=253402300799).contains(&at.timestamp()))
                .unwrap_or_else(Utc::now);
            let reply_to = id(tags.get("reply-parent-msg-id")).map(|id| Reply {
                id: id.into(),
                name: tags.text("reply-parent-display-name", 50),
            });
            let paid = tags
                .get("bits")
                .parse::<u32>()
                .ok()
                .map(|bits| format!("{bits} bits"));
            let shared_from = id(tags.get("source-room-id"))
                .filter(|&room| room != tags.get("room-id"))
                .map(str::to_owned);
            Item::Message(Box::new(Message {
                id: id(tags.get("id"))?.into(),
                at: sent.to_rfc3339_opts(SecondsFormat::Millis, true),
                author: author(&tags, login)?,
                text,
                parts,
                reply_to,
                paid,
                notice,
                shared_from,
            }))
        }
        _ => return None,
    };
    Some(Command::Entry(channel, item))
}

fn author(tags: &Tags<'_>, login: &str) -> Option<Author> {
    let mut name = tags.text("display-name", 50);
    if name.trim().is_empty() {
        name = clean(login, 50, None);
    }
    let color = tags.get("color");
    let color = (color.len() == 7
        && color.starts_with('#')
        && color[1..].bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| color.to_owned());
    let badges: Vec<String> = tags
        .get("badges")
        .split(',')
        .filter(|badge| {
            badge
                .split_once('/')
                .is_some_and(|(name, ver)| id(name).is_some() && id(ver).is_some())
        })
        .take(32)
        .map(str::to_owned)
        .collect();
    let has = |name| {
        badges
            .iter()
            .any(|b| b.split_once('/').is_some_and(|(k, _)| k == name))
    };
    let roles = [
        ("owner", has("broadcaster")),
        ("moderator", has("moderator") || tags.get("mod") == "1"),
        ("vip", has("vip") || tags.get("vip") == "1"),
        (
            "member",
            has("subscriber") || has("founder") || tags.get("subscriber") == "1",
        ),
        ("verified", has("partner")),
    ]
    .into_iter()
    .filter(|(_, yes)| *yes)
    .map(|(role, _)| role.into())
    .collect();
    Some(Author {
        id: id(tags.get("user-id"))?.into(),
        name,
        color,
        badges,
        roles,
    })
}

// Characters that don't show can hide text from people that a model still
// reads. Drop all but the few that emoji and some scripts need, and never
// keep a run of those.
//
// Positions in Twitch's emote tag count Unicode scalars before cleaning.
// Map them to output byte boundaries in the same pass as the cleaning.
fn clean(raw: &str, limit: usize, mut offsets: Option<&mut Vec<usize>>) -> String {
    let categories = CodePointMapData::<GeneralCategory>::new();
    let invisible = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let mut out = String::new();
    let mut last = ' ';
    let mut marks = 0;
    let mut kept = 0;
    let mut flag = 0;
    let mut cr = false;
    for (i, c) in raw.char_indices() {
        if kept == limit {
            break;
        }
        if let Some(ref mut offsets) = offsets {
            offsets.push(out.len());
        }
        let after_cr = cr;
        cr = c == '\r';
        if c == '🏴' {
            // The three subdivision flags: England, Scotland and Wales.
            flag = ["gbeng", "gbsct", "gbwls"].iter().any(|code| {
                raw[i..].chars().skip(1).take(6).map(u32::from).eq(code
                    .bytes()
                    .map(|b| 0xe0000 + u32::from(b))
                    .chain([0xe007f]))
            }) as usize
                * 6;
            if kept + 7 > limit {
                flag = 0;
            }
        }
        let c = match c {
            '\n' if after_cr => continue,
            '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}' => ' ',
            '\u{e0000}'..='\u{e007f}' if flag != 0 => {
                flag -= 1;
                c
            }
            // Text or emoji style, right after what it styles.
            '\u{fe0e}' | '\u{fe0f}' if !last.is_whitespace() && !invisible.contains(last) => c,
            // Joiners, which can follow a style.
            '\u{200c}' | '\u{200d}'
                if !last.is_whitespace() && !matches!(last, '\u{200c}' | '\u{200d}') =>
            {
                c
            }
            '\u{fff9}'..='\u{fffb}' => continue,
            c if c.is_control() || invisible.contains(c) => continue,
            c => c,
        };
        if matches!(
            categories.get(c),
            GeneralCategory::NonspacingMark
                | GeneralCategory::SpacingMark
                | GeneralCategory::EnclosingMark
        ) {
            marks += 1;
            if marks > 4 {
                continue;
            }
        } else if !invisible.contains(c) {
            // A joiner doesn't start a new character: marks after it still
            // stack on the one before.
            marks = 0;
        }
        last = c;
        out.push(c);
        kept += 1;
    }
    if let Some(offsets) = offsets {
        offsets.push(out.len());
    }
    out
}

fn message_text(raw: &str, tag: &str) -> (String, Vec<Part>) {
    if tag.is_empty() {
        return (clean(raw, 1000, None), Vec::new());
    }
    let mut offsets = Vec::new();
    let text = clean(raw, 1000, Some(&mut offsets));
    let mut ranges = Vec::new();
    'groups: for group in tag.split('/') {
        let Some((emote, places)) = group.split_once(':') else {
            return (text, Vec::new());
        };
        let Some(emote) = id(emote) else { continue };
        for place in places.split(',') {
            let Some((a, b)) = place.split_once('-') else {
                continue;
            };
            let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) else {
                continue;
            };
            if a <= b && b < offsets.len() - 1 && offsets[a] < offsets[b + 1] {
                ranges.push((offsets[a], offsets[b + 1], emote));
                if ranges.len() == 128 {
                    break 'groups;
                }
            }
        }
    }
    ranges.sort_unstable();
    let mut parts = Vec::new();
    let mut pos = 0;
    for (from, end, emote) in ranges {
        if from < pos {
            continue;
        }
        if from > pos {
            parts.push(Part::Text {
                text: text[pos..from].into(),
            });
        }
        parts.push(Part::Emote {
            emote: text[from..end].into(),
            url: format!("https://static-cdn.jtvnw.net/emoticons/v2/{emote}/default/dark/2.0"),
        });
        pos = end;
    }
    if pos != 0 && pos < text.len() {
        parts.push(Part::Text {
            text: text[pos..].into(),
        });
    }
    (text, parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_text_and_names() {
        let line = "@display-name=al\\sice\\:\\r\\n\u{61c}\u{202e}dev\u{2069};user-id=52;id=xyz;badges=moderator/1,subscriber/2;color=#cdef00;reply-parent-msg-id=m1;reply-parent-display-name=Jo\u{200e};tmi-sent-ts=1700000000123;emotes=25:2-6;bits=50;source-room-id=7;room-id=8 :alice!a@a PRIVMSG #demo :🎥 Kappa a\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{1b}\u{e0061}\u{e007f}\u{2028}go";
        let Some(Command::Entry("demo", Item::Message(m))) = parse(line) else {
            panic!()
        };
        assert_eq!(m.author.name, "al ice; dev");
        assert_eq!(m.author.roles, ["moderator", "member"]);
        assert_eq!(m.at, "2023-11-14T22:13:20.123Z");
        assert_eq!(m.reply_to.unwrap().name, "Jo");
        assert_eq!(m.paid.as_deref(), Some("50 bits"));
        assert_eq!(m.shared_from.as_deref(), Some("7"));
        assert_eq!(m.text, "🎥 Kappa a\u{301}\u{301}\u{301}\u{301} go");
        assert!(
            matches!(&m.parts[1], Part::Emote { emote, url } if emote == "Kappa" && url.ends_with("/25/default/dark/2.0"))
        );
    }

    #[test]
    fn invisible_tags_only_in_flags() {
        let flag = "🏴\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}";
        assert_eq!(clean(flag, 50, None), flag);
        assert_eq!(clean(flag, 5, None), "🏴");
        assert_eq!(
            clean(
                "🏴\u{e0061}\u{e0062}\u{e007f}\u{e0001}hey\0\r\nthere",
                50,
                None
            ),
            "🏴hey there"
        );
        assert_eq!(clean(&"🎥".repeat(1001), 1000, None).chars().count(), 1000);
    }

    #[test]
    fn invisible_characters_carry_nothing() {
        let marks = "\u{301}".repeat(4);
        for (raw, shown) in [
            // Joiners don't restart the count of stacked marks.
            (
                format!("a{}", format!("{marks}\u{200d}").repeat(50)),
                format!("a{marks}\u{200d}"),
            ),
            (
                format!("a{}", format!("{marks}\u{200b}").repeat(50)),
                format!("a{marks}"),
            ),
            // Bytes as variation selectors, bits as invisible operators.
            ("😀\u{fe00}\u{fe0a}\u{e0101}\u{e01ef}!".into(), "😀!".into()),
            (
                "a\u{2062}\u{2064}\u{2062}\u{2060}\u{ad}\u{3164}\u{fff9}b".into(),
                "ab".into(),
            ),
            (
                "\u{200d}\u{fe0f}a\u{fe0f}\u{fe0e}\u{fe0f}".into(),
                "a\u{fe0f}".into(),
            ),
        ] {
            assert_eq!(clean(&raw, 1000, None), shown);
        }
        for kept in [
            "👩🏻\u{200d}❤\u{fe0f}\u{200d}👨 🏳\u{fe0f}\u{200d}🌈 1\u{fe0f}\u{20e3}",
            "می\u{200c}خواهم क\u{94d}\u{200d}ष",
        ] {
            assert_eq!(clean(kept, 1000, None), kept);
        }
        let blank = "@id=a;user-id=1;display-name=\u{3164} :lee!l@l PRIVMSG #room :";
        assert!(parse(&format!("{blank}\u{3164}\u{200b}")).is_none());
        let Some(Command::Entry(_, Item::Message(m))) = parse(&format!("{blank}hi")) else {
            panic!()
        };
        assert_eq!(m.author.name, "lee");
    }

    #[test]
    fn hostile_tags_and_ranges() {
        let prefix = "@id=abc;user-id=52;emotes=";
        for tag in [
            "25:18446744073709551615-18446744073709551615",
            "../../a:0-0",
            "a:7-1,0-9999",
            "#:0-0",
        ] {
            let line = format!("{prefix}{tag} :x PRIVMSG #room :🌳");
            let Some(Command::Entry(_, Item::Message(m))) = parse(&line) else {
                panic!()
            };
            assert!(m.parts.is_empty());
        }
        let line = format!(
            "{prefix}25:{} :x PRIVMSG #room :{}",
            "0-0,".repeat(3000),
            "🌳".repeat(500)
        );
        let Some(Command::Entry(_, Item::Message(m))) = parse(&line) else {
            panic!()
        };
        assert_eq!(m.parts.len(), 2);
        assert!(parse(&format!("{line}{}", "a".repeat(MAX_LINE))).is_none());
    }
}
