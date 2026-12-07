#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{Duration, Utc};

const WORKING_PANE: &str =
    r#"echo '{"result":{"agents":[{"pane_id":"w1:p1","agent":"claude","agent_status":"working","agent_session":{"value":"s1"}}]}}'; exit 0"#;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("herdr-usage-threshold-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_herdr(dir: &Path) -> PathBuf {
    let path = dir.join("herdr");
    let script = format!(
        "#!/bin/sh\nif [ \"$1 $2\" = \"agent list\" ]; then\n{WORKING_PANE}\nfi\necho '{{\"result\":{{}}}}'\n"
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn hook_over_threshold(name: &str, config_file: Option<&str>, extra: &[&str]) -> String {
    let dir = scratch(name);
    let herdr = fake_herdr(&dir);
    let reset = Utc::now() + Duration::hours(3);
    let state = dir.join("state.json");
    let meter = dir.join("meter.json");
    let config_dir = dir.join("config");
    fs::create_dir_all(&config_dir).unwrap();
    if let Some(text) = config_file {
        fs::write(config_dir.join("config.toml"), text).unwrap();
    }
    fs::write(&state, r#"{"wrap":null}"#).unwrap();
    fs::write(
        &meter,
        format!(r#"{{"limits":[{{"kind":"seven_day","percentUsed":93,"resetsAt":"{}"}}]}}"#, reset.to_rfc3339()),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-usage"))
        .args(["hook", "--provider", "claude", "--dry-run", "--state"])
        .arg(&state)
        .arg("--meter")
        .arg(&meter)
        .arg("--herdr")
        .arg(&herdr)
        .args(extra)
        .env("HOME", &dir)
        .env("HERDR_PLUGIN_STATE_DIR", &dir)
        .env("HERDR_PLUGIN_CONFIG_DIR", &config_dir)
        .env_remove("HERDR_PLUGIN_ID")
        .env_remove("HERDR_PLUGIN_EVENT")
        .env_remove("HERDR_PLUGIN_EVENT_JSON")
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn by_default_the_panes_save_and_keep_working() {
    let log = hook_over_threshold("default", None, &[]);
    assert!(log.contains("agent prompt w1:p1"), "{log}");
    assert!(log.contains("Guarda tu avance sin detenerte"), "{log}");
    assert!(!log.contains("No empieces nada nuevo;"), "{log}");
    assert!(log.contains("siguen trabajando"), "{log}");
    assert!(log.contains("\"panes\":[{\"pane_id\":\"w1:p1\""), "{log}");
}

#[test]
fn stop_in_the_config_file_brings_back_the_wrap_up() {
    let log = hook_over_threshold("stop", Some("on_threshold = \"stop\"\n"), &[]);
    assert!(log.contains("No empieces nada nuevo;"), "{log}");
    assert!(log.contains("Pedí cierre ordenado a 1 pane"), "{log}");
}

#[test]
fn notify_only_shows_the_notification() {
    let log = hook_over_threshold("notify", Some("on_threshold = \"notify\"\n"), &[]);
    assert!(!log.contains("agent prompt"), "{log}");
    assert!(log.contains("notification show"), "{log}");
    assert!(log.contains("\"panes\":[]"), "{log}");
}

#[test]
fn the_command_line_wins_over_the_config_file() {
    let log = hook_over_threshold("flag", Some("on_threshold = \"notify\"\n"), &["--on-threshold", "checkpoint"]);
    assert!(log.contains("Guarda tu avance sin detenerte"), "{log}");
}

#[test]
fn a_broken_config_file_falls_back_to_the_default() {
    let log = hook_over_threshold("broken", Some("on_threshold = \"cortar\"\n"), &[]);
    assert!(log.contains("uso los valores por defecto"), "{log}");
    assert!(log.contains("Guarda tu avance sin detenerte"), "{log}");
}

#[test]
fn the_threshold_in_the_config_file_is_respected() {
    let log = hook_over_threshold("high", Some("threshold = 95\n"), &[]);
    assert!(!log.contains("agent prompt"), "{log}");
    assert!(!log.contains("estado nuevo"), "{log}");
}
