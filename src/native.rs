// Protocol 2 of the sidecar line: the native pieces the hosted app asks the
// shell for, and the OS events it passes back.
//
// The messages, their codec and the rule that anything short of the user's
// answer is a cancel live in the `tauri-shell-protocol` crate (protocol/),
// which CI tests without building Servo. This file is the shell's side of it:
// it shows the dialogs, notifications and menus, and writes the answers.
//
// Every request the sidecar sends is answered exactly once. A dialog with no
// window to sit on, a dialog the OS cannot show faithfully, or a request this
// shell cannot read is answered as a cancel at once, because the sidecar waits
// for an answer and a confirmation it never hears about blocks the ones after.
//
// Generic over the Tauri runtime so it type-checks against the stock runtime
// as well as Servo's.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};
use tauri::menu::{AboutMetadata, Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Manager, Runtime, Theme, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder, FilePath};
use tauri_shell_protocol::{
    close_decision, encode, menu_role_plan, speaks_this_protocol, AboutApp, CloseDecision, Confirm,
    DialogButtons, DialogFilter, DialogPress, HeldClose, MenuEntry, MenuRole, MenuRolePlan,
    ShellMessage, CLOSE_ANSWER_WAIT, PROTOCOL_VERSION,
};

/// Notifications whose clicks are waited for at once. Each one holds a thread
/// until the notification is dismissed, so past this many a notification is
/// shown without reporting its click.
const NOTIFICATIONS_WAITING_FOR_CLICKS: usize = 8;

pub fn window_label(win_id: u64) -> String {
    format!("win-{win_id}")
}

/// What the shell knows about the sidecar's side of the line, behind one lock
/// so a message that waits for the hello cannot slip past it.
#[derive(Default)]
struct Greeting {
    /// The sidecar said hello with this shell's protocol version.
    protocol_2: bool,
    /// Events for a protocol 2 sidecar that came before its hello: links the
    /// shell was opened with, second launches.
    waiting: Vec<ShellMessage>,
}

/// The shell's end of the line: the sidecar's stdin, and what the shell knows
/// about the sidecar on the other end. It exists before the sidecar does, so
/// plugins that start first (single instance) have somewhere to queue.
#[derive(Default)]
pub struct Line {
    stdin: Mutex<Option<ChildStdin>>,
    greeting: Mutex<Greeting>,
    protocol_2: AtomicBool,
    /// Windows whose OS close is held for the sidecar's `close-answer`.
    held_closes: Mutex<HashMap<u64, HeldClose>>,
    /// When the sidecar last wrote any line to its stdout.
    last_heard: Mutex<Option<Instant>>,
    theme_sent: AtomicBool,
    notifications_waiting: AtomicUsize,
}

impl Line {
    pub fn new() -> Arc<Self> {
        Arc::new(Line::default())
    }

    /// Takes the sidecar's stdin and says hello on it before anything else is
    /// written, so the sidecar knows what it is talking to from its first line.
    pub fn attach(&self, stdin: ChildStdin) {
        if let Ok(mut slot) = self.stdin.lock() {
            *slot = Some(stdin);
        }
        self.send(&ShellMessage::Hello {
            protocol: PROTOCOL_VERSION,
        });
    }

    pub fn send(&self, message: &ShellMessage) {
        if let Ok(mut stdin) = self.stdin.lock() {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(encode(message).as_bytes());
                let _ = stdin.flush();
            }
        }
    }

    pub fn speaks_protocol_2(&self) -> bool {
        self.protocol_2.load(Ordering::SeqCst)
    }

    /// The sidecar's `hello`. Only a sidecar of this version gets protocol 2
    /// events (held closes, theme, links, second launches); an older one still
    /// gets windows.
    pub fn sidecar_said_hello(&self, protocol: u32) {
        if !speaks_this_protocol(protocol) {
            eprintln!(
                "[shell] the sidecar speaks protocol {protocol}, this shell {PROTOCOL_VERSION}: \
                 windows only, no native dialogs"
            );
            return;
        }
        // The flag is set, and the queue sent, under the lock `after_hello`
        // takes, so nothing queued in between is left behind.
        let Ok(mut greeting) = self.greeting.lock() else {
            return;
        };
        greeting.protocol_2 = true;
        self.protocol_2.store(true, Ordering::SeqCst);
        for message in std::mem::take(&mut greeting.waiting) {
            self.send(&message);
        }
    }

    /// An event for a protocol 2 sidecar: sent now if it has said hello, or
    /// when it does.
    pub fn after_hello(&self, message: ShellMessage) {
        let Ok(mut greeting) = self.greeting.lock() else {
            return;
        };
        if greeting.protocol_2 {
            self.send(&message);
        } else {
            greeting.waiting.push(message);
        }
    }

    pub fn window_event(&self, win_id: u64, event: &str) {
        self.send(&ShellMessage::WindowEvent {
            win_id,
            event: event.to_string(),
        });
    }

    /// The sidecar wrote a line (any line, logging included): it is alive.
    pub fn heard_from_sidecar(&self) {
        if let Ok(mut last) = self.last_heard.lock() {
            *last = Some(Instant::now());
        }
    }

    /// An OS close of `win_id`: whether to hold it for the sidecar's answer.
    /// Every OS close is reported, so a close the sidecar missed is asked again.
    pub fn hold_close(&self, win_id: u64) -> bool {
        if !self.speaks_protocol_2() {
            return false;
        }
        let now = Instant::now();
        let heard = self.last_heard.lock().ok().and_then(|last| *last);
        let Ok(mut held) = self.held_closes.lock() else {
            return false;
        };
        let decision = close_decision(held.get(&win_id).copied(), heard, now);
        match decision {
            CloseDecision::GoThrough => {
                eprintln!(
                    "[shell] window {win_id}: no close-answer and nothing from the sidecar in {}s: closing it",
                    CLOSE_ANSWER_WAIT.as_secs()
                );
                held.remove(&win_id);
                false
            }
            CloseDecision::Hold(entry) => {
                held.insert(win_id, entry);
                true
            }
        }
    }

    fn release_close(&self, win_id: u64) -> bool {
        self.held_closes
            .lock()
            .map(|mut held| held.remove(&win_id).is_some())
            .unwrap_or(false)
    }

    /// The OS theme, at the first window and on every change.
    pub fn theme(&self, theme: Theme, changed: bool) {
        if !self.speaks_protocol_2() {
            return;
        }
        if changed || !self.theme_sent.swap(true, Ordering::SeqCst) {
            self.send(&ShellMessage::Theme {
                dark: theme == Theme::Dark,
            });
        }
    }
}

fn window<R: Runtime>(app: &AppHandle<R>, win_id: u64) -> Option<WebviewWindow<R>> {
    app.get_webview_window(&window_label(win_id))
}

// ---------------------------------------------------------------------------
// Message boxes
//
// Shown with rfd directly rather than through the dialog plugin. rfd reports a
// pressed button by its label and anything else (Esc, closing the dialog, a
// failure) as no label, on every backend. The plugin instead turns a dismissal
// into the label of whichever button sits in the cancel position, so the
// button order would decide what Esc means. Here the order decides only what
// Return presses: the first button is the default on macOS (NSAlert), Windows
// (task dialog default 0) and GTK (no default response; first in focus order).

fn dialog_level(kind: &str) -> MessageLevel {
    match kind {
        "warning" => MessageLevel::Warning,
        "error" => MessageLevel::Error,
        _ => MessageLevel::Info,
    }
}

fn dialog_press(result: MessageDialogResult) -> DialogPress {
    match result {
        MessageDialogResult::Ok => DialogPress::Ok,
        MessageDialogResult::Yes => DialogPress::Yes,
        MessageDialogResult::No => DialogPress::No,
        MessageDialogResult::Cancel => DialogPress::Cancel,
        MessageDialogResult::Custom(label) => DialogPress::Custom(label),
    }
}

/// A confirm's answer, sent exactly once: with the button pressed, or, if
/// it is dropped unsent (the dialog never ran, its closure was dropped, its
/// thread panicked), with the cancel button.
struct ConfirmReply {
    line: Arc<Line>,
    confirm: Option<Confirm>,
}

impl ConfirmReply {
    fn send(mut self, pressed: Option<usize>) {
        if let Some(confirm) = self.confirm.take() {
            self.line.send(&confirm.answer(pressed));
        }
    }
}

impl Drop for ConfirmReply {
    fn drop(&mut self) {
        if let Some(confirm) = self.confirm.take() {
            self.line.send(&confirm.answer(None));
        }
    }
}

pub fn confirm<R: Runtime>(app: &AppHandle<R>, line: &Arc<Line>, confirm: Confirm) {
    let Some(parent) = window(app, confirm.win_id) else {
        eprintln!(
            "[shell] confirm {} names window {}, which is not open: cancelled",
            confirm.id, confirm.win_id
        );
        line.send(&confirm.answer(None));
        return;
    };
    let Some(layout) = confirm.layout() else {
        eprintln!(
            "[shell] confirm {} cannot be shown as a native dialog ({} buttons, cancel {}): cancelled",
            confirm.id,
            confirm.buttons.len(),
            confirm.cancel_id
        );
        line.send(&confirm.answer(None));
        return;
    };
    let text = match confirm.detail.as_deref() {
        Some(detail) if !detail.is_empty() => format!("{}\n\n{detail}", confirm.message),
        _ => confirm.message.clone(),
    };
    // rfd's button sets are only shapes here: every press comes back by label.
    let buttons = match &layout.buttons {
        DialogButtons::One(first) => MessageButtons::OkCustom(first.clone()),
        DialogButtons::Two(first, second) => {
            MessageButtons::OkCancelCustom(first.clone(), second.clone())
        }
        DialogButtons::Three(first, second, third) => {
            MessageButtons::YesNoCancelCustom(first.clone(), second.clone(), third.clone())
        }
    };
    let title = confirm.title.clone().unwrap_or_default();
    let level = dialog_level(&confirm.kind);
    let reply = ConfirmReply {
        line: line.clone(),
        confirm: Some(confirm),
    };
    let shown = app.run_on_main_thread(move || {
        let dialog = AsyncMessageDialog::new()
            .set_level(level)
            .set_title(title)
            .set_description(text)
            .set_buttons(buttons)
            .set_parent(&parent)
            .show();
        std::thread::spawn(move || {
            let result = tauri::async_runtime::block_on(dialog);
            reply.send(layout.pressed(&dialog_press(result)));
        });
    });
    // On an error the closure, and with it the reply, is dropped: a cancel.
    if let Err(error) = shown {
        eprintln!("[shell] could not show a confirm: {error}");
    }
}

// ---------------------------------------------------------------------------
// File pickers

fn paths(picked: Option<Vec<FilePath>>) -> Option<Vec<String>> {
    let paths: Vec<String> = picked?
        .into_iter()
        .filter_map(|path| path.into_path().ok())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    (!paths.is_empty()).then_some(paths)
}

fn file_dialog<R: Runtime>(
    app: &AppHandle<R>,
    parent: &WebviewWindow<R>,
    title: Option<&str>,
    default_path: Option<&str>,
    filters: &[DialogFilter],
) -> FileDialogBuilder<R> {
    let mut dialog = app.dialog().file().set_parent(parent);
    if let Some(title) = title {
        dialog = dialog.set_title(title);
    }
    // Electron's defaultPath is a directory to start in, or a file to suggest.
    if let Some(default_path) = default_path.filter(|path| !path.is_empty()) {
        let path = PathBuf::from(default_path);
        if path.is_dir() {
            dialog = dialog.set_directory(&path);
        } else {
            if let Some(directory) = path.parent().filter(|dir| dir.is_dir()) {
                dialog = dialog.set_directory(directory);
            }
            if let Some(name) = path.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
        }
    }
    for filter in filters {
        let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        dialog = dialog.add_filter(&filter.name, &extensions);
    }
    dialog
}

#[allow(clippy::too_many_arguments)]
pub fn open_dialog<R: Runtime>(
    app: &AppHandle<R>,
    line: &Arc<Line>,
    id: u64,
    win_id: u64,
    title: Option<String>,
    default_path: Option<String>,
    directory: bool,
    multiple: bool,
    filters: Vec<DialogFilter>,
) {
    let Some(parent) = window(app, win_id) else {
        line.send(&ShellMessage::DialogAnswer { id, paths: None });
        return;
    };
    let dialog = file_dialog(
        app,
        &parent,
        title.as_deref(),
        default_path.as_deref(),
        &filters,
    );
    let line = line.clone();
    let answer = move |picked: Option<Vec<FilePath>>| {
        line.send(&ShellMessage::DialogAnswer {
            id,
            paths: paths(picked),
        })
    };
    match (directory, multiple) {
        (true, true) => dialog.pick_folders(answer),
        (true, false) => dialog.pick_folder(move |path| answer(path.map(|path| vec![path]))),
        (false, true) => dialog.pick_files(answer),
        (false, false) => dialog.pick_file(move |path| answer(path.map(|path| vec![path]))),
    }
}

pub fn save_dialog<R: Runtime>(
    app: &AppHandle<R>,
    line: &Arc<Line>,
    id: u64,
    win_id: u64,
    title: Option<String>,
    default_path: Option<String>,
    filters: Vec<DialogFilter>,
) {
    let Some(parent) = window(app, win_id) else {
        line.send(&ShellMessage::DialogAnswer { id, paths: None });
        return;
    };
    let line = line.clone();
    file_dialog(
        app,
        &parent,
        title.as_deref(),
        default_path.as_deref(),
        &filters,
    )
    .save_file(move |path| {
        line.send(&ShellMessage::DialogAnswer {
            id,
            paths: paths(path.map(|path| vec![path])),
        })
    });
}

// ---------------------------------------------------------------------------
// Notifications, trash

/// Shows a notification. On Linux a click on it comes back as
/// `notification-click`; macOS shows it without reporting clicks, since an
/// unbundled process cannot receive them.
pub fn notify(line: &Arc<Line>, app_name: Option<String>, id: u64, title: String, body: String) {
    let mut notification = notify_rust::Notification::new();
    notification.summary(&title).body(&body);
    if let Some(name) = app_name.as_deref() {
        notification.appname(name);
    }
    // Only Linux reports clicks, and waiting for one holds a thread until the
    // notification goes away, so only so many are waited for at once.
    let waits = cfg!(all(unix, not(target_os = "macos")))
        && line.notifications_waiting.fetch_add(1, Ordering::SeqCst)
            < NOTIFICATIONS_WAITING_FOR_CLICKS;
    if !waits {
        if cfg!(all(unix, not(target_os = "macos"))) {
            line.notifications_waiting.fetch_sub(1, Ordering::SeqCst);
        }
        // Off the line's reader thread: a first show can be slow (macOS).
        // No click will be reported, so the sidecar can drop its handler.
        let line = line.clone();
        std::thread::spawn(move || {
            if let Err(error) = notification.show() {
                eprintln!("[shell] notification {id} failed: {error}");
            }
            line.send(&ShellMessage::NotificationClosed { id });
        });
        return;
    }
    let line = line.clone();
    std::thread::spawn(move || {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            notification.action("default", "Open");
            let mut clicked = false;
            match notification.show() {
                Ok(handle) => handle.wait_for_action(|action| {
                    if action == "default" {
                        clicked = true;
                        line.send(&ShellMessage::NotificationClick { id });
                    }
                }),
                Err(error) => eprintln!("[shell] notification {id} failed: {error}"),
            }
            // Dismissed, expired or never shown: the sidecar drops its handler.
            if !clicked {
                line.send(&ShellMessage::NotificationClosed { id });
            }
        }
        line.notifications_waiting.fetch_sub(1, Ordering::SeqCst);
    });
}

pub fn trash(line: &Arc<Line>, id: u64, path: String) {
    let line = line.clone();
    std::thread::spawn(move || {
        let ok = match trash::delete(Path::new(&path)) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("[shell] could not move {path} to the trash: {error}");
                false
            }
        };
        line.send(&ShellMessage::TrashAnswer { id, ok });
    });
}

// ---------------------------------------------------------------------------
// The app menu

/// The OS's own item for `role`, labelled as the sidecar labels it.
fn predefined_item<R: Runtime>(
    app: &AppHandle<R>,
    role: MenuRole,
    label: &str,
    about: Option<&AboutApp>,
) -> tauri::Result<PredefinedMenuItem<R>> {
    let text = Some(label);
    match role {
        MenuRole::Undo => PredefinedMenuItem::undo(app, text),
        MenuRole::Redo => PredefinedMenuItem::redo(app, text),
        MenuRole::Cut => PredefinedMenuItem::cut(app, text),
        MenuRole::Copy => PredefinedMenuItem::copy(app, text),
        MenuRole::Paste => PredefinedMenuItem::paste(app, text),
        MenuRole::SelectAll => PredefinedMenuItem::select_all(app, text),
        MenuRole::Minimize => PredefinedMenuItem::minimize(app, text),
        MenuRole::Zoom => PredefinedMenuItem::maximize(app, text),
        MenuRole::ToggleFullscreen => PredefinedMenuItem::fullscreen(app, text),
        MenuRole::Hide => PredefinedMenuItem::hide(app, text),
        MenuRole::HideOthers => PredefinedMenuItem::hide_others(app, text),
        MenuRole::Unhide => PredefinedMenuItem::show_all(app, text),
        MenuRole::Services => PredefinedMenuItem::services(app, text),
        MenuRole::Front => PredefinedMenuItem::bring_all_to_front(app, text),
        // Named for the sidecar's app, or Tauri fills in the shell's own name and version.
        MenuRole::About => PredefinedMenuItem::about(
            app,
            text,
            about.map(|about| AboutMetadata {
                name: Some(about.name.clone()),
                version: Some(about.version.clone()),
                ..Default::default()
            }),
        ),
    }
}

/// The item for `entry`, or `None` for a role this OS has no item for and
/// the sidecar would not run (`menu_role_plan`).
fn menu_item<R: Runtime>(
    app: &AppHandle<R>,
    entry: &MenuEntry,
) -> tauri::Result<Option<MenuItemKind<R>>> {
    match entry {
        MenuEntry::Separator { .. } => Ok(Some(MenuItemKind::Predefined(
            PredefinedMenuItem::separator(app)?,
        ))),
        MenuEntry::Item {
            id,
            label,
            enabled,
            items: Some(children),
            ..
        } => {
            let submenu = Submenu::with_id(app, id.as_str(), label, *enabled)?;
            for child in children {
                if let Some(item) = menu_item(app, child)? {
                    submenu.append(&item)?;
                }
            }
            Ok(Some(MenuItemKind::Submenu(submenu)))
        }
        MenuEntry::Item {
            id,
            label,
            enabled,
            accelerator,
            role,
            about,
            items: None,
        } => match menu_role_plan(role.as_deref(), std::env::consts::OS) {
            MenuRolePlan::Omit => Ok(None),
            MenuRolePlan::Native(role) => Ok(Some(MenuItemKind::Predefined(predefined_item(
                app,
                role,
                label,
                about.as_ref(),
            )?))),
            MenuRolePlan::Plain => {
                // An accelerator this platform cannot parse loses the shortcut, not the item.
                let item =
                    MenuItem::with_id(app, id.as_str(), label, *enabled, accelerator.as_deref())
                        .or_else(|_| {
                            MenuItem::with_id(app, id.as_str(), label, *enabled, None::<&str>)
                        })?;
                Ok(Some(MenuItemKind::MenuItem(item)))
            }
        },
    }
}

/// Replaces the app menu with the sidecar's. The sidecar's menu names the OS
/// items itself (`role`), including macOS's app menu, so nothing of Tauri's
/// default menu is kept.
pub fn set_menu<R: Runtime>(app: &AppHandle<R>, entries: &[MenuEntry]) -> tauri::Result<()> {
    let menu = Menu::new(app)?;
    for entry in entries {
        if let Some(item) = menu_item(app, entry)? {
            menu.append(&item)?;
        }
    }
    app.set_menu(menu)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Window close

/// The sidecar's answer to a close the shell is holding. Closing destroys the
/// window, which does not ask again; keeping it open needs nothing.
pub fn close_answer<R: Runtime>(app: &AppHandle<R>, line: &Line, win_id: u64, close: bool) {
    if !line.release_close(win_id) || !close {
        return;
    }
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        if let Some(window) = window(&app, win_id) {
            if let Err(error) = window.destroy() {
                eprintln!("[shell] could not close window {win_id}: {error}");
            }
        }
    });
}
