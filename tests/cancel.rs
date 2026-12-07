#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{Duration, Utc};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("herdr-usage-test-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_herdr(dir: &Path, agent_list: &str) -> PathBuf {
    let path = dir.join("herdr");
    let script = format!(
        "#!/bin/sh\nif [ \"$1 $2\" = \"agent list\" ]; then\n{agent_list}\nfi\necho '{{\"result\":{{}}}}'\n"
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn hook_with_cooled_wrap(name: &str, agent_list: &str, on_threshold: &str) -> String {
    let dir = scratch(name);
    let herdr = fake_herdr(&dir, agent_list);
    let reset = Utc::now() + Duration::hours(3);
    let resume = (reset + Duration::minutes(2)).to_rfc3339();
    let state = dir.join("state.json");
    let meter = dir.join("meter.json");
    fs::write(
        &state,
        format!(
            r#"{{"wrap":{{"resume_at":"{resume}","kinds":["seven_day"],"panes":[{{"pane_id":"w1:p1","session":"s1"}}]}},"timer_for":"{resume}"}}"#
        ),
    )
    .unwrap();
    fs::write(
        &meter,
        format!(r#"{{"limits":[{{"kind":"seven_day","percentUsed":10,"resetsAt":"{}"}}]}}"#, reset.to_rfc3339()),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-usage"))
        .args(["hook", "--provider", "claude", "--dry-run", "--state"])
        .arg(&state)
        .arg("--meter")
        .arg(&meter)
        .arg("--herdr")
        .arg(&herdr)
        .args(["--on-threshold", on_threshold])
        .env("HOME", &dir)
        .env("HERDR_PLUGIN_STATE_DIR", &dir)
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
fn cancel_tells_the_panes_and_clears_the_wrap() {
    let log = hook_with_cooled_wrap(
        "listed",
        r#"echo '{"result":{"agents":[{"pane_id":"w1:p1","agent":"claude","agent_status":"idle","agent_session":{"value":"s1"}}]}}'; exit 0"#,
        "stop",
    );
    assert!(log.contains("agent prompt w1:p1"), "{log}");
    assert!(log.contains("estado nuevo: {\"wrap\":null}"), "{log}");
}

#[test]
fn cancel_keeps_the_wrap_when_the_panes_cannot_be_listed() {
    let log = hook_with_cooled_wrap("unlisted", r#"echo '{"error":"sin servidor"}'; exit 1"#, "stop");
    assert!(log.contains("no pude listar los agentes"), "{log}");
    assert!(!log.contains("estado nuevo"), "{log}");
    assert!(!log.contains("systemctl"), "{log}");
}

#[test]
fn checkpoint_cancel_clears_the_wrap_without_writing_to_the_panes() {
    let log = hook_with_cooled_wrap("checkpoint", r#"echo '{"error":"sin servidor"}'; exit 1"#, "checkpoint");
    assert!(!log.contains("agent prompt"), "{log}");
    assert!(log.contains("aviso cancelado"), "{log}");
    assert!(log.contains("estado nuevo: {\"wrap\":null}"), "{log}");
}

#[test]
fn reset_names_the_other_sessions_left_with_an_open_wrap() {
    let dir = scratch("reset");
    let resume = (Utc::now() + Duration::hours(3)).to_rfc3339();
    let open = format!(r#"{{"wrap":{{"resume_at":"{resume}","kinds":["seven_day"],"panes":[]}}}}"#);
    fs::write(dir.join("tania.json"), &open).unwrap();
    fs::write(dir.join("quiet.json"), r#"{"wrap":null}"#).unwrap();
    fs::write(dir.join("default.json"), &open).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-usage"))
        .args(["reset", "--provider", "claude", "--dry-run"])
        .env("HOME", &dir)
        .env("HERDR_PLUGIN_STATE_DIR", &dir)
        .env_remove("HERDR_PLUGIN_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(printed.contains("la sesión tania"), "{printed}");
    assert!(!printed.contains("la sesión quiet"), "{printed}");
    assert!(!printed.contains("la sesión default"), "{printed}");
}
