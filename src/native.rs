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

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::menu::{Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Manager, Runtime, Theme, WebviewWindow};
use tauri_plugin_dialog::{
    DialogExt, FileDialogBuilder, FilePath, MessageDialogButtons, MessageDialogKind,
    MessageDialogResult,
};
use tauri_shell_protocol::{
    encode, speaks_this_protocol, Confirm, DialogButtons, DialogFilter, DialogPress, MenuEntry,
    ShellMessage, PROTOCOL_VERSION,
};

pub fn window_label(win_id: u64) -> String {
    format!("win-{win_id}")
}

/// The shell's end of the line: the sidecar's stdin, and what the shell knows
/// about the sidecar on the other end.
pub struct Line {
    stdin: Mutex<ChildStdin>,
    /// The sidecar said hello with this shell's protocol version.
    protocol_2: AtomicBool,
    /// Windows whose OS close is held until the sidecar's `close-answer`.
    held_closes: Mutex<HashSet<u64>>,
    theme_sent: AtomicBool,
    /// Links the shell was launched with, sent once the sidecar is listening.
    launch_urls: Mutex<Vec<String>>,
}

impl Line {
    /// Takes the sidecar's stdin and says hello on it straight away, before
    /// anything else is written, so the sidecar knows what it is talking to
    /// from its first line.
    pub fn open(stdin: ChildStdin) -> Arc<Self> {
        let line = Arc::new(Line {
            stdin: Mutex::new(stdin),
            protocol_2: AtomicBool::new(false),
            held_closes: Mutex::new(HashSet::new()),
            theme_sent: AtomicBool::new(false),
            launch_urls: Mutex::new(Vec::new()),
        });
        line.send(&ShellMessage::Hello {
            protocol: PROTOCOL_VERSION,
        });
        line
    }

    pub fn send(&self, message: &ShellMessage) {
        if let Ok(mut stdin) = self.stdin.lock() {
            let _ = stdin.write_all(encode(message).as_bytes());
            let _ = stdin.flush();
        }
    }

    pub fn speaks_protocol_2(&self) -> bool {
        self.protocol_2.load(Ordering::SeqCst)
    }

    /// The sidecar's `hello`. Only a sidecar of this version gets protocol 2
    /// events (held closes, theme, links); an older one still gets windows.
    pub fn sidecar_said_hello(&self, protocol: u32) {
        if !speaks_this_protocol(protocol) {
            eprintln!(
                "[shell] the sidecar speaks protocol {protocol}, this shell {PROTOCOL_VERSION}: \
                 windows only, no native dialogs"
            );
            return;
        }
        self.protocol_2.store(true, Ordering::SeqCst);
        let urls = std::mem::take(&mut *self.launch_urls.lock().expect("launch urls lock"));
        for url in urls {
            self.send(&ShellMessage::OpenUrl { url });
        }
    }

    /// A link to open: sent now if the sidecar is listening, or when it says hello.
    pub fn open_url(&self, url: String) {
        if self.speaks_protocol_2() {
            self.send(&ShellMessage::OpenUrl { url });
        } else if let Ok(mut pending) = self.launch_urls.lock() {
            pending.push(url);
        }
    }

    pub fn window_event(&self, win_id: u64, event: &str) {
        self.send(&ShellMessage::WindowEvent {
            win_id,
            event: event.to_string(),
        });
    }

    /// An OS close of `win_id`: whether the shell should hold it for the
    /// sidecar's answer. A close already held is not reported again.
    pub fn hold_close(&self, win_id: u64) -> (bool, bool) {
        if !self.speaks_protocol_2() {
            return (false, true);
        }
        let newly = self
            .held_closes
            .lock()
            .map(|mut held| held.insert(win_id))
            .unwrap_or(true);
        (true, newly)
    }

    fn release_close(&self, win_id: u64) -> bool {
        self.held_closes
            .lock()
            .map(|mut held| held.remove(&win_id))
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

fn dialog_kind(kind: &str) -> MessageDialogKind {
    match kind {
        "warning" => MessageDialogKind::Warning,
        "error" => MessageDialogKind::Error,
        _ => MessageDialogKind::Info,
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
    let buttons = match &layout.buttons {
        DialogButtons::One(only) => MessageDialogButtons::OkCustom(only.clone()),
        DialogButtons::Two(first, cancel) => {
            MessageDialogButtons::OkCancelCustom(first.clone(), cancel.clone())
        }
        DialogButtons::Three(first, second, cancel) => {
            MessageDialogButtons::YesNoCancelCustom(first.clone(), second.clone(), cancel.clone())
        }
    };
    let mut dialog = app
        .dialog()
        .message(text)
        .kind(dialog_kind(&confirm.kind))
        .buttons(buttons)
        .parent(&parent);
    if let Some(title) = confirm.title.as_deref() {
        dialog = dialog.title(title);
    }
    let line = line.clone();
    dialog.show_with_result(move |result| {
        let pressed = layout.pressed(&dialog_press(result));
        line.send(&confirm.answer(pressed));
    });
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
    let line = line.clone();
    std::thread::spawn(move || {
        let mut notification = notify_rust::Notification::new();
        notification.summary(&title).body(&body);
        if let Some(name) = app_name.as_deref() {
            notification.appname(name);
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        notification.action("default", "Open");
        match notification.show() {
            #[cfg(all(unix, not(target_os = "macos")))]
            Ok(handle) => handle.wait_for_action(|action| {
                if action == "default" {
                    line.send(&ShellMessage::NotificationClick { id });
                }
            }),
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            Ok(_) => {
                let _ = (&line, id);
            }
            Err(error) => eprintln!("[shell] notification {id} failed: {error}"),
        }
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

fn menu_item<R: Runtime>(app: &AppHandle<R>, entry: &MenuEntry) -> tauri::Result<MenuItemKind<R>> {
    match entry {
        MenuEntry::Separator { .. } => Ok(MenuItemKind::Predefined(PredefinedMenuItem::separator(
            app,
        )?)),
        MenuEntry::Item {
            id,
            label,
            enabled,
            items: Some(children),
            ..
        } => {
            let submenu = Submenu::with_id(app, id.as_str(), label, *enabled)?;
            for child in children {
                submenu.append(&menu_item(app, child)?)?;
            }
            Ok(MenuItemKind::Submenu(submenu))
        }
        MenuEntry::Item {
            id,
            label,
            enabled,
            accelerator,
            items: None,
        } => {
            // An accelerator this platform cannot parse loses the shortcut, not the item.
            let item = MenuItem::with_id(app, id.as_str(), label, *enabled, accelerator.as_deref())
                .or_else(|_| MenuItem::with_id(app, id.as_str(), label, *enabled, None::<&str>))?;
            Ok(MenuItemKind::MenuItem(item))
        }
    }
}

/// Replaces the app menu with the sidecar's. On macOS the default menu stays
/// underneath: its app and Edit menus carry the copy, paste and quit roles
/// the sidecar's menu has no way to name, so a sidecar menu with the same
/// label is merged into the default one rather than replacing it.
pub fn set_menu<R: Runtime>(app: &AppHandle<R>, entries: &[MenuEntry]) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    let menu = Menu::default(app)?;
    #[cfg(not(target_os = "macos"))]
    let menu = Menu::new(app)?;
    let existing: Vec<Submenu<R>> = menu
        .items()?
        .into_iter()
        .filter_map(|item| match item {
            MenuItemKind::Submenu(submenu) => Some(submenu),
            _ => None,
        })
        .collect();
    for entry in entries {
        let same_label = match entry {
            MenuEntry::Item {
                label,
                items: Some(_),
                ..
            } => existing
                .iter()
                .find(|submenu| submenu.text().is_ok_and(|text| text == *label)),
            _ => None,
        };
        match (same_label, entry) {
            (
                Some(submenu),
                MenuEntry::Item {
                    items: Some(children),
                    ..
                },
            ) => {
                if !children.is_empty() {
                    submenu.append(&PredefinedMenuItem::separator(app)?)?;
                }
                for child in children {
                    submenu.append(&menu_item(app, child)?)?;
                }
            }
            _ => menu.append(&menu_item(app, entry)?)?,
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
