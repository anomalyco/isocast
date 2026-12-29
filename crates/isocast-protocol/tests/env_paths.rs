use std::path::PathBuf;
use std::process::Command;

const CHILD: &str = "ISOCAST_QA_ENV_PATHS_CHILD";

fn probe(root: &std::path::Path, mode: &str, extra: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let home = root.join("home");
    let run = root.join("run");
    let data = root.join("xdg-data");
    let local = root.join("localappdata");
    let roaming = root.join("appdata");
    for dir in [&home, &run, &data, &local, &roaming] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mut command = Command::new(exe);
    command
        .arg("--exact")
        .arg("env_paths_child")
        .arg("--nocapture")
        .env_clear()
        .env(CHILD, mode)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_RUNTIME_DIR", &run)
        .env("LOCALAPPDATA", &local)
        .env("APPDATA", &roaming)
        .env("ISOCAST_SOCKET", "")
        .env("ISOCAST_SETUP", "")
        .env("ISOCAST_PLUGINS", "")
        .env("ISOCAST_DAEMON", "")
        .env("ISOCAST_LOG_DIR", "");
    for (key, value) in extra {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "child {mode} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn empty_overrides_count_as_unset_in_a_fresh_process() {
    let root = std::env::temp_dir().join(format!(
        "isocast-env-paths-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let custom = root.join("custom");
    let sock = custom.join("engine.sock");
    let setup = custom.join("live.toml");
    let plugins = custom.join("plugins");
    probe(&root, "empty", &[]);
    probe(
        &root,
        "set",
        &[
            ("ISOCAST_SOCKET", sock.to_str().unwrap()),
            ("ISOCAST_SETUP", setup.to_str().unwrap()),
            ("ISOCAST_PLUGINS", plugins.to_str().unwrap()),
            ("ISOCAST_DAEMON", custom.join("isocastd").to_str().unwrap()),
            ("QA_EXPECT_SOCKET", sock.to_str().unwrap()),
            ("QA_EXPECT_SETUP", setup.to_str().unwrap()),
            ("QA_EXPECT_PLUGINS", plugins.to_str().unwrap()),
        ],
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn env_paths_child() {
    let Some(mode) = std::env::var_os(CHILD) else {
        return;
    };
    use isocast_protocol::api;
    match mode.to_str().unwrap() {
        "empty" => {
            assert_eq!(api::path_env("ISOCAST_SOCKET"), None);
            assert_eq!(api::path_env("ISOCAST_SETUP"), None);
            assert_eq!(api::path_env("ISOCAST_PLUGINS"), None);
            assert_eq!(api::path_env("ISOCAST_DAEMON"), None);
            let default_socket = api::default_socket_path();
            assert_eq!(api::socket_path(), default_socket);
            assert_eq!(api::lock_path(), default_socket.with_extension("lock"));
            if cfg!(target_os = "linux") {
                assert_eq!(
                    api::daemon_file("log"),
                    api::support_folder().join("isocastd.log")
                );
            } else {
                assert_eq!(
                    api::daemon_file("log"),
                    default_socket.with_extension("log")
                );
            }
            assert_eq!(api::setup_path(), api::support_folder().join("setup.toml"));
            assert_eq!(api::plugins_path(), api::support_folder().join("plugins"));
        }
        "set" => {
            let env_path = |key: &str| PathBuf::from(std::env::var_os(key).unwrap());
            let sock = env_path("QA_EXPECT_SOCKET");
            assert_eq!(api::socket_path(), sock);
            assert_eq!(api::lock_path(), sock.with_extension("lock"));
            assert_eq!(api::daemon_file("log"), sock.with_extension("log"));
            assert_eq!(api::setup_path(), env_path("QA_EXPECT_SETUP"));
            assert_eq!(api::plugins_path(), env_path("QA_EXPECT_PLUGINS"));
            assert_eq!(
                api::path_env("ISOCAST_DAEMON"),
                Some(env_path("ISOCAST_DAEMON"))
            );
        }
        other => panic!("unknown mode {other}"),
    }
}
