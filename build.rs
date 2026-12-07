// Every command the app itself registers (`invoke_handler`) must be listed
// here. Listing them makes tauri-build generate a permission for each, and
// with an app ACL in place Tauri checks every command a page invokes against
// the capability set, which for the frontend is empty
// (capabilities/frontend.json). Without the list, an app command would be
// callable from any local page whatever the capabilities say.
//
// The shell registers none today, so the list is empty and the page reaches
// only plugin commands, which Tauri always checks.
// protocol/tests/frontend_capabilities.rs fails if src/ registers a command
// that is missing here, or grants a capability in code.
const APP_COMMANDS: &[&str] = &[];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS)),
    )
    .expect("failed to run tauri-build");
}
