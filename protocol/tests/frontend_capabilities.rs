//! The frontend's Tauri capability set is empty: no window's page may call a
//! single Tauri command (`capabilities/frontend.json`). Native confirmations
//! must be answered by the OS dialog alone, so a page that could open a dialog,
//! send a notification or touch the filesystem through Tauri would undo that.
//!
//! It lives in the protocol crate, not the shell's, because this crate builds
//! without Servo: CI runs it on every change in seconds.

use std::fs;
use std::path::{Path, PathBuf};

fn shell_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the protocol crate sits in the shell's repository")
        .to_path_buf()
}

fn json(path: &Path) -> serde_json::Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every capability file tauri-build would pick up (JSON or TOML) is checked.
fn capability_files() -> Vec<PathBuf> {
    let dir = shell_root().join("capabilities");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.expect("readable capabilities directory").path())
        .collect();
    files.sort();
    files
}

#[test]
fn every_capability_grants_the_frontend_nothing() {
    let files = capability_files();
    assert!(
        !files.is_empty(),
        "capabilities/ must hold the frontend's capability"
    );
    for file in &files {
        assert_eq!(
            file.extension().and_then(|ext| ext.to_str()),
            Some("json"),
            "{}: only JSON capabilities, so this test reads every one",
            file.display()
        );
        let capability = json(file);
        let permissions = capability
            .get("permissions")
            .and_then(|permissions| permissions.as_array())
            .unwrap_or_else(|| panic!("{}: no permissions list", file.display()));
        assert!(
            permissions.is_empty(),
            "{} grants {permissions:?}: the frontend's capability set must stay empty",
            file.display()
        );
        assert!(
            capability.get("remote").is_none(),
            "{}: no capability for remote URLs",
            file.display()
        );
    }
}

#[test]
fn the_config_adds_no_capability_and_no_global_tauri() {
    let config = json(&shell_root().join("tauri.conf.json"));
    let app = &config["app"];
    assert_eq!(
        app.get("withGlobalTauri").and_then(|value| value.as_bool()),
        Some(false),
        "the page must not get window.__TAURI__"
    );
    // Capabilities listed in the config, inline or by name, would bypass the files above.
    let listed = app["security"].get("capabilities");
    let names: Vec<&str> = listed
        .and_then(|value| value.as_array())
        .map(|entries| entries.iter().filter_map(|entry| entry.as_str()).collect())
        .unwrap_or_default();
    let entries = listed
        .and_then(|value| value.as_array())
        .map_or(0, Vec::len);
    assert_eq!(
        names.len(),
        entries,
        "no inline capabilities in tauri.conf.json"
    );
    assert!(
        names.iter().all(|name| *name == "frontend"),
        "tauri.conf.json enables {names:?}; only the empty frontend capability may be"
    );
}
