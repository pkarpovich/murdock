//! The script that the application runs to install its workers, with an `uv` that only writes its calls.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

const UV: &str = r#"#!/bin/sh
echo "$@ $UV_PROJECT_ENVIRONMENT" >> "$(dirname "$0")/calls"
test "$1" != "$(cat "$(dirname "$0")/broken" 2>/dev/null)"
"#;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn mac() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let uv = dir.path().join("bin/uv");
    write(&uv, UV);
    fs::set_permissions(&uv, PermissionsExt::from_mode(0o755)).unwrap();
    write(&dir.path().join("app/one/worker.py"), "new");
    write(&dir.path().join("app/two/worker.py"), "new");
    dir
}

fn install(dir: &Path, path: &str) -> Output {
    Command::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scripts/install_workers.sh"
    ))
    .args([dir.join("app"), dir.join("my workers")])
    .env("PATH", path)
    .env("UV_PROJECT_ENVIRONMENT", "/another/environment")
    .output()
    .unwrap()
}

fn with_uv(dir: &Path) -> String {
    format!("{}:/usr/bin:/bin", dir.join("bin").display())
}

#[test]
fn an_update_replaces_the_program_and_keeps_the_environment() {
    let mac = mac();
    let dir = mac.path();
    let one = dir.join("my workers/one");
    write(&one.join("worker.py"), "old");
    write(&one.join("removed.py"), "old");
    write(&one.join(".venv/bin/python"), "python");

    let output = install(dir, &with_uv(dir));
    assert!(output.status.success(), "{output:?}");

    assert_eq!(fs::read_to_string(one.join("worker.py")).unwrap(), "new");
    assert!(!one.join("removed.py").exists());
    assert!(one.join(".venv/bin/python").exists());
    assert!(dir.join("my workers/two/worker.py").exists());
    let calls = fs::read_to_string(dir.join("bin/calls")).unwrap();
    let mut commands = Vec::new();
    for line in calls.lines() {
        let command = line.split(' ').next().unwrap();
        assert!(command != "sync" || line.ends_with(" .venv"), "{line}");
        commands.push(command);
    }
    assert_eq!(commands, ["sync", "sync", "run"]);
}

#[test]
fn a_failure_of_uv_ends_the_installation() {
    for step in ["sync", "run"] {
        let mac = mac();
        write(&mac.path().join("bin/broken"), step);
        let output = install(mac.path(), &with_uv(mac.path()));
        assert!(!output.status.success(), "{step}");
    }
}

#[test]
fn a_mac_without_uv_gets_the_command_that_installs_it() {
    let mac = mac();
    let output = install(mac.path(), "/usr/bin:/bin");
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("brew install uv"), "{message}");
    assert!(!mac.path().join("my workers").exists());
}
