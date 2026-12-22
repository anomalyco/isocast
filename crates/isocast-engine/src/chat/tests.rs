use super::*;

fn settings() -> ChatSource {
    ChatSource::new("Someone")
}

#[test]
fn the_page_can_reach_only_twitch_and_run_only_its_own_script() {
    // The channel is checked before it gets here; the page doesn't rely on it.
    let html = html(&settings(), "</script><script>alert(1)</script>", TWITCH);
    assert!(!html.contains("<script>"), "an unnamed script");
    assert_eq!(html.matches("</script>").count(), 2);
    let policy = html.split("content=\"").nth(1).unwrap();
    let policy = policy.split('"').next().unwrap();
    assert!(policy.starts_with("default-src 'none';"), "{policy}");
    assert!(!policy.contains("unsafe"), "{policy}");
    let hosts: Vec<_> = policy.split("//").skip(1).collect();
    assert_eq!(hosts.len(), 2, "{policy}");
    assert!(policy.contains("img-src https://static-cdn.jtvnw.net;"));
    assert!(policy.contains("connect-src wss://irc-ws.chat.twitch.tv;"));
}

#[test]
fn the_page_file_is_private_and_goes_with_its_source() {
    let page = Page::write(&settings()).unwrap();
    let path = page.path();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("\"someone\"")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::fs::metadata(path.parent().unwrap()).unwrap();
        assert_eq!(folder.permissions().mode() & 0o077, 0);
    }
    drop(page);
    assert!(!path.exists());
    assert!(Page::write(&ChatSource::new("no such name")).is_err());
}

#[test]
fn what_the_page_says_opens_warns_or_fails_the_source() {
    let said = Said::default();
    assert!(!said.joined());
    said.hear("warn trying again");
    assert!(!said.joined());
    assert_eq!(said.warning().as_deref(), Some("trying again"));
    said.hear("warn ");
    assert!(!said.joined());
    assert_eq!(said.hear("ready"), None);
    assert!(said.joined());
    assert_eq!(said.hear("warn it can't be reached"), None);
    assert!(said.joined());
    assert_eq!(said.warning().as_deref(), Some("it can't be reached"));
    said.hear("warn ");
    assert_eq!(said.warning(), None);

    let said = Said::default();
    said.hear("warn trying again");
    assert_eq!(
        said.hear("fail no such channel").as_deref(),
        Some("no such channel")
    );
    assert!(!said.joined());
}

/// Runs the page's own script in JavaScriptCore, without a page: `lines` are
/// taken from the server one by one, and the messages left are returned with
/// what each line meant.
#[cfg(target_os = "macos")]
fn chat(settings: serde_json::Value, lines: &[&str]) -> (serde_json::Value, serde_json::Value) {
    let driver = format!(
        "{}\n(() => {{ const chat = new Chat({settings}); \
         const said = {}.map((line) => chat.take(line)); \
         return JSON.stringify([chat.messages, said]); }})()",
        include_str!("chat.js"),
        serde_json::to_string(lines).unwrap(),
    );
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", &driver])
        .output()
        .expect("osascript runs JavaScriptCore");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: [serde_json::Value; 2] = serde_json::from_slice(&output.stdout).unwrap();
    let [messages, said] = result;
    (messages, said)
}

#[cfg(target_os = "macos")]
fn all() -> serde_json::Value {
    serde_json::json!({ "name_colors": true, "hide_commands": true, "max_messages": 50 })
}

#[cfg(target_os = "macos")]
fn say(id: &str, login: &str, tags: &str, text: &str) -> String {
    format!(
        "@id={id};user-id=u-{login};display-name={login}{tags} \
         :{login}!{login}@{login}.tmi.twitch.tv PRIVMSG #someone :{text}"
    )
}

#[cfg(target_os = "macos")]
fn texts(messages: &serde_json::Value) -> Vec<String> {
    let parts = |m: &serde_json::Value| -> String {
        let parts = m["parts"].as_array().unwrap().iter();
        parts.map(|p| p["text"].as_str().unwrap()).collect()
    };
    messages.as_array().unwrap().iter().map(parts).collect()
}

#[cfg(target_os = "macos")]
#[test]
fn hostile_messages_stay_text() {
    let markup = "<img src=x onerror=alert(1)><script>alert(2)</script>";
    let lines = [
        say("1", "ann", ";color=url(//evil);emotes=..%2fx?y:0-3", markup),
        // An emote's id and places are checked, wherever they point.
        say(
            "2",
            "ann",
            ";emotes=25:0-4/x\"onload=:6-9/1:90-99/7:5-2",
            "Kappa hi there",
        ),
        // Text that reorders or piles up over its neighbours.
        say(
            "3",
            "ann",
            "",
            &format!("a\u{202e}b\u{2066}c z{}", "\u{0301}".repeat(60)),
        ),
        say("4", "ann", ";emotes=1:4-8", "👩‍🚀 Kappa"),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (messages, _) = chat(all(), &lines);
    let texts = texts(&messages);
    assert_eq!(texts[0], markup);
    let color = messages[0]["color"].as_str().unwrap();
    assert!(
        isocast_protocol::Color(color.into()).rgba().is_some(),
        "{color}"
    );
    assert_eq!(messages[0]["parts"].as_array().unwrap().len(), 1);
    let parts = messages[1]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(
        (&parts[0]["emote"], &parts[1]["emote"]),
        (&"25".into(), &serde_json::Value::Null)
    );
    assert!(
        texts[2].starts_with("abc z") && texts[2].chars().count() < 12,
        "{:?}",
        texts[2]
    );
    // Places count code points, and an emoji is several.
    assert_eq!(messages[3]["parts"][1]["text"], "Kappa");
}

#[cfg(target_os = "macos")]
#[test]
fn moderators_remove_a_message_a_person_or_everything() {
    let mut lines = vec![
        say("1", "ann", "", "one"),
        say("2", "bob", "", "two"),
        say("3", "bob", "", "three"),
        say("4", "cat", "", "four"),
        "@login=ann;target-msg-id=1 :tmi.twitch.tv CLEARMSG #someone :one".to_string(),
    ];
    let left = |lines: &[String]| {
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (messages, said) = chat(all(), &lines);
        (
            texts(&messages),
            said.as_array().unwrap().last().unwrap().clone(),
        )
    };
    let removed = serde_json::json!({ "removed": true });
    assert_eq!(
        left(&lines),
        (
            vec!["two".into(), "three".into(), "four".into()],
            removed.clone()
        )
    );
    lines.push(
        "@ban-duration=600;target-user-id=u-bob :tmi.twitch.tv CLEARCHAT #someone :bob".into(),
    );
    assert_eq!(left(&lines), (vec!["four".into()], removed.clone()));
    lines.push(":tmi.twitch.tv CLEARCHAT #someone".into());
    assert_eq!(left(&lines), (Vec::<String>::new(), removed));
}

#[cfg(target_os = "macos")]
#[test]
fn it_answers_the_server_and_shows_what_the_settings_say() {
    let mut settings = all();
    settings["channel"] = "someone".into();
    settings["max_messages"] = 2.into();
    settings["name_colors"] = false.into();
    let lines = [
        ":tmi.twitch.tv 001 justinfan1 :Welcome, GLHF!",
        "@room-id=1;slow=0 :tmi.twitch.tv ROOMSTATE #someone",
        "PING :tmi.twitch.tv",
        ":tmi.twitch.tv RECONNECT",
        &say("1", "ann", ";color=#0000FF", "first"),
        &say("2", "ann", "", "!uptime"),
        &say("3", "ann", "", "!!! what"),
        // The same message, from a second connection taking over.
        &say("3", "ann", "", "!!! what"),
        &say("4", "ann", "", "\u{1}ACTION waves\u{1}"),
        "@login=bob;id=5;msg-id=resub;system-msg=bob\\ssubscribed :tmi.twitch.tv USERNOTICE #someone",
        ":tmi.twitch.tv ROOMSTATE #elsewhere",
    ];
    let (messages, said) = chat(settings, &lines);
    assert_eq!(texts(&messages), ["!!! what", "waves"]);
    assert_eq!(messages[0]["color"], "");
    assert_eq!(said[0]["welcome"], true);
    assert_eq!(said[1]["joined"], true);
    assert_eq!(said[lines.len() - 1]["joined"], false);
    assert_eq!(said[2]["send"], "PONG :tmi.twitch.tv");
    assert_eq!(said[3]["move"], true);
    // A name too dark for a dark picture is lightened, not replaced.
    let (messages, _) = chat(all(), &lines[4..5]);
    let color = messages[0]["color"].as_str().unwrap().to_string();
    let [r, g, b, _] = isocast_protocol::Color(color).rgba().unwrap();
    assert!(b > r && b > g && r > 0.3, "{r} {g} {b}");
}
