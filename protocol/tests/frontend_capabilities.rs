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

/// The shell's Rust sources, comments stripped, so a mention in prose does not count.
fn shell_sources() -> Vec<(PathBuf, String)> {
    let mut sources = Vec::new();
    let mut dirs = vec![shell_root().join("src")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        {
            let path = entry.expect("readable source directory").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let text = fs::read_to_string(&path).expect("readable source");
                let code: String = text
                    .lines()
                    .map(|line| line.split("//").next().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\n");
                sources.push((path, code));
            }
        }
    }
    sources
}

/// The names in build.rs's `APP_COMMANDS`.
fn app_commands() -> Vec<String> {
    let build = fs::read_to_string(shell_root().join("build.rs")).expect("build.rs");
    let list = build
        .split("const APP_COMMANDS: &[&str] = &[")
        .nth(1)
        .and_then(|rest| rest.split("];").next())
        .expect("build.rs declares APP_COMMANDS");
    list.split(',')
        .map(|name| name.trim().trim_matches('"').to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

#[test]
fn the_page_can_call_no_app_command_the_capabilities_do_not_grant() {
    let build = fs::read_to_string(shell_root().join("build.rs")).expect("build.rs");
    assert!(
        build.contains(".app_manifest(") && build.contains(".commands(APP_COMMANDS)"),
        "build.rs must pass APP_COMMANDS to tauri-build's AppManifest, or app commands skip the ACL"
    );
    let listed = app_commands();
    for (path, code) in shell_sources() {
        for granting in ["add_capability", ".capabilities(", "Capability {"] {
            assert!(
                !code.contains(granting),
                "{} grants a capability in code ({granting}); the frontend's set is capabilities/ alone",
                path.display()
            );
        }
        let handlers = code.matches("invoke_handler(").count();
        let generated: Vec<&str> = code
            .split("generate_handler![")
            .skip(1)
            .filter_map(|rest| rest.split(']').next())
            .collect();
        assert_eq!(
            handlers,
            generated.len(),
            "{}: every invoke_handler must be a generate_handler! list this test can read",
            path.display()
        );
        for name in generated
            .iter()
            .flat_map(|list| list.split(','))
            .map(|name| name.trim().rsplit("::").next().unwrap_or("").to_string())
            .filter(|name| !name.is_empty())
        {
            assert!(
                listed.contains(&name),
                "{} registers the command '{name}', which build.rs's APP_COMMANDS does not list, \
                 so the page could call it without a permission",
                path.display()
            );
        }
    }
}
