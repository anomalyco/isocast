#![no_main]

use isocast_chat::twitch::{Command, MAX_LINE, parse};
use isocast_protocol::chat::{Item, Part};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &str| {
    let _ = parse(input);
    if input.len() >= MAX_LINE {
        return;
    }
    // Exercise text and emotes even when the input isn't an IRC line.
    let line = format!("@user-id=12;id=msg;emotes={input} :a PRIVMSG #room :{input}");
    if let Some(Command::Entry(_, Item::Message(message))) = parse(&line) {
        assert!(message.text.chars().count() <= 1000);
        assert!(message.author.name.chars().count() <= 50);
        assert!(!message.text.chars().any(|c| c.is_control()
            || matches!(c, '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{e0100}'..='\u{e01ef}')));
        // Joiners and styles only ever come one of each after a character.
        assert!(
            !message.text.contains("\u{200d}\u{200d}")
                && !message.text.contains("\u{fe0f}\u{fe0f}")
        );
        if !message.parts.is_empty() {
            let mut whole = String::new();
            for part in &message.parts {
                match part {
                    Part::Text { text } => whole.push_str(text),
                    Part::Emote { emote, url } => {
                        assert!(url.starts_with("https://static-cdn.jtvnw.net/emoticons/v2/"));
                        whole.push_str(emote);
                    }
                }
            }
            assert_eq!(message.text, whole);
        }
    }
});
