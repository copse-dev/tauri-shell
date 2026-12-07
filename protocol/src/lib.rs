//! The line protocol between the shell and the Node sidecar it spawns.
//!
//! One JSON object per line. The sidecar's lines arrive on its stdout and
//! carry the `@tauri-shell ` prefix, so the rest of its stdout stays free for
//! logging; the shell's lines go to the sidecar's stdin unprefixed.
//!
//! Both ends open with `hello` and the [`PROTOCOL_VERSION`] they speak. The
//! window messages (`create-window`, `window`, `window-event`) predate it and
//! work with any sidecar. Everything else is for a sidecar that said hello
//! with this version. A message either end does not know is ignored, or, if it
//! asks for an answer, answered with `error`, which the sidecar takes as a
//! cancel. A native dialog is answered only with the button the user pressed;
//! anything else (no window, an error, a shell going away) is its cancel
//! button ([`Confirm::answer`]).

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Marks the sidecar's protocol lines on its stdout.
pub const PREFIX: &str = "@tauri-shell ";

/// The version this shell speaks. A change to any message below bumps it, in
/// the same release as the sidecar that speaks it.
pub const PROTOCOL_VERSION: u32 = 2;

/// Whether a sidecar's `hello` names the version this shell speaks.
pub fn speaks_this_protocol(protocol: u32) -> bool {
    protocol == PROTOCOL_VERSION
}

// ---------------------------------------------------------------------------
// Sidecar → shell

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "op")]
pub enum SidecarMessage {
    #[serde(rename = "hello")]
    Hello { protocol: u32 },
    #[serde(rename = "create-window", rename_all = "camelCase")]
    CreateWindow {
        win_id: u64,
        url: String,
        width: Option<f64>,
        height: Option<f64>,
        min_width: Option<f64>,
        min_height: Option<f64>,
        title: Option<String>,
        show: Option<bool>,
        background_color: Option<String>,
    },
    #[serde(rename = "window", rename_all = "camelCase")]
    Window { win_id: u64, action: String },
    #[serde(rename = "confirm")]
    Confirm(Confirm),
    #[serde(rename = "open-dialog", rename_all = "camelCase")]
    OpenDialog {
        id: u64,
        win_id: u64,
        title: Option<String>,
        default_path: Option<String>,
        directory: bool,
        multiple: bool,
        filters: Vec<DialogFilter>,
    },
    #[serde(rename = "save-dialog", rename_all = "camelCase")]
    SaveDialog {
        id: u64,
        win_id: u64,
        title: Option<String>,
        default_path: Option<String>,
        filters: Vec<DialogFilter>,
    },
    #[serde(rename = "notify")]
    Notify {
        id: u64,
        title: String,
        body: String,
    },
    /// The whole app menu, replacing any before it.
    #[serde(rename = "menu")]
    Menu { items: Vec<MenuEntry> },
    #[serde(rename = "trash")]
    Trash { id: u64, path: String },
    /// Whether the OS close the shell is holding for `win_id` goes ahead.
    #[serde(rename = "close-answer", rename_all = "camelCase")]
    CloseAnswer { win_id: u64, close: bool },
}

/// The ops this shell knows, for telling an unknown message from a malformed one.
const SIDECAR_OPS: [&str; 10] = [
    "hello",
    "create-window",
    "window",
    "confirm",
    "open-dialog",
    "save-dialog",
    "notify",
    "menu",
    "trash",
    "close-answer",
];

/// A native message box, as Electron's `showMessageBox` takes one.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Confirm {
    pub id: u64,
    pub win_id: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub message: String,
    pub detail: Option<String>,
    pub buttons: Vec<String>,
    pub default_id: usize,
    pub cancel_id: usize,
}

impl Confirm {
    /// The answer to send: the button pressed if the dialog has it, and its
    /// cancel button for anything else, including no answer at all.
    pub fn answer(&self, pressed: Option<usize>) -> ShellMessage {
        let response = match pressed {
            Some(index) if index < self.buttons.len() => index,
            _ => self.cancel_id,
        };
        ShellMessage::ConfirmAnswer {
            id: self.id,
            response,
        }
    }
}

/// The buttons a native message box shows, in order. The first is the
/// dialog's default, the one Return presses: macOS's NSAlert, Windows' task
/// dialog (`nDefaultButton` 0) and GTK (no default response, first button in
/// focus order) all make it so.
#[derive(Debug, Clone, PartialEq)]
pub enum DialogButtons {
    One(String),
    Two(String, String),
    Three(String, String, String),
}

/// What the OS reports for a message box: the label of the button pressed, or
/// anything else, which is a dismissal (Esc, closing it, a failure).
#[derive(Debug, Clone, PartialEq)]
pub enum DialogPress {
    Ok,
    Yes,
    No,
    Cancel,
    Custom(String),
}

/// How a [`Confirm`] is shown, and how what the OS reports maps back to its buttons.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmLayout {
    pub buttons: DialogButtons,
    labels: Vec<String>,
}

impl Confirm {
    /// The dialog to show, or `None` when it cannot be shown faithfully: no
    /// buttons or more than three, a `cancelId` that is not one of them, or two
    /// buttons with the same label (a press could not be told apart). The
    /// shell answers such a confirm with its cancel button without asking.
    ///
    /// The button Return should press goes first: `defaultId`, as Electron
    /// honours it, or the cancel button when `defaultId` is not a button. The
    /// others keep their order. No position stands for cancel: Esc only binds
    /// to a button titled "Cancel" on macOS, so a dismissal is told from a
    /// press by the OS reporting no label ([`ConfirmLayout::pressed`]).
    pub fn layout(&self) -> Option<ConfirmLayout> {
        let count = self.buttons.len();
        if count == 0 || count > 3 || self.cancel_id >= count {
            return None;
        }
        let unique = self
            .buttons
            .iter()
            .enumerate()
            .all(|(i, label)| !self.buttons[..i].contains(label));
        if !unique {
            return None;
        }
        let default = if self.default_id < count {
            self.default_id
        } else {
            self.cancel_id
        };
        let mut order = vec![default];
        order.extend((0..count).filter(|i| *i != default));
        let label = |slot: usize| self.buttons[order[slot]].clone();
        let buttons = match count {
            1 => DialogButtons::One(label(0)),
            2 => DialogButtons::Two(label(0), label(1)),
            _ => DialogButtons::Three(label(0), label(1), label(2)),
        };
        Some(ConfirmLayout {
            buttons,
            labels: self.buttons.clone(),
        })
    }
}

impl ConfirmLayout {
    /// The sidecar's index of the button the OS reports pressed, or `None` for
    /// a dismissal or anything that is not one of this dialog's labels (which
    /// [`Confirm::answer`] turns into the cancel button).
    pub fn pressed(&self, press: &DialogPress) -> Option<usize> {
        match press {
            DialogPress::Custom(label) => self.labels.iter().position(|own| own == label),
            _ => None,
        }
    }

    /// The label in the default position, the one Return presses.
    pub fn default_label(&self) -> &str {
        match &self.buttons {
            DialogButtons::One(first)
            | DialogButtons::Two(first, _)
            | DialogButtons::Three(first, _, _) => first,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct DialogFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MenuEntry {
    Separator {
        separator: bool,
    },
    Item {
        id: String,
        label: String,
        enabled: bool,
        accelerator: Option<String>,
        /// An OS item the sidecar names (`copy`, `minimize`); see [`MenuRole`].
        /// Kept as text, so a role this shell does not know is a plain item
        /// rather than a menu that fails to parse.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        /// On the `about` entry: the app the About panel names. Without it
        /// the panel would name the shell, and its version.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<AboutApp>,
        items: Option<Vec<MenuEntry>>,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct AboutApp {
    pub name: String,
    pub version: String,
}

/// The OS menu items a sidecar's entry can name in `role`, by Electron's
/// role name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRole {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Minimize,
    Zoom,
    ToggleFullscreen,
    Hide,
    HideOthers,
    Unhide,
    Services,
    Front,
    About,
}

impl MenuRole {
    pub fn parse(role: &str) -> Option<Self> {
        Some(match role {
            "undo" => Self::Undo,
            "redo" => Self::Redo,
            "cut" => Self::Cut,
            "copy" => Self::Copy,
            "paste" => Self::Paste,
            "selectAll" => Self::SelectAll,
            "minimize" => Self::Minimize,
            "zoom" => Self::Zoom,
            "togglefullscreen" => Self::ToggleFullscreen,
            "hide" => Self::Hide,
            "hideOthers" => Self::HideOthers,
            "unhide" => Self::Unhide,
            "services" => Self::Services,
            "front" => Self::Front,
            "about" => Self::About,
            _ => return None,
        })
    }

    /// Whether the OS has its own item for the role on `os` (as in
    /// `std::env::consts::OS`), going by what Tauri's predefined items
    /// support there. Linux has only the clipboard items and About.
    pub fn native_on(self, os: &str) -> bool {
        match os {
            "macos" => true,
            "windows" => matches!(
                self,
                Self::Undo
                    | Self::Redo
                    | Self::Cut
                    | Self::Copy
                    | Self::Paste
                    | Self::SelectAll
                    | Self::Minimize
                    | Self::Zoom
                    | Self::Hide
                    | Self::About
            ),
            _ => matches!(
                self,
                Self::Cut | Self::Copy | Self::Paste | Self::SelectAll | Self::About
            ),
        }
    }

    /// Whether the sidecar runs the role itself when its item comes back as
    /// a `menu-click`.
    pub fn sidecar_runs(self) -> bool {
        matches!(self, Self::Minimize | Self::Zoom)
    }
}

/// How the shell draws an entry, given its `role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRolePlan {
    /// The OS's own item.
    Native(MenuRole),
    /// A plain item, whose click goes back to the sidecar.
    Plain,
    /// Nothing: no OS item here, and nothing the sidecar would run.
    Omit,
}

pub fn menu_role_plan(role: Option<&str>, os: &str) -> MenuRolePlan {
    let Some(role) = role.and_then(MenuRole::parse) else {
        return MenuRolePlan::Plain;
    };
    if role.native_on(os) {
        MenuRolePlan::Native(role)
    } else if role.sidecar_runs() {
        MenuRolePlan::Plain
    } else {
        MenuRolePlan::Omit
    }
}

// ---------------------------------------------------------------------------
// Shell → sidecar

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "op")]
pub enum ShellMessage {
    #[serde(rename = "hello")]
    Hello { protocol: u32 },
    #[serde(rename = "window-event", rename_all = "camelCase")]
    WindowEvent { win_id: u64, event: String },
    #[serde(rename = "confirm-answer")]
    ConfirmAnswer { id: u64, response: usize },
    /// `paths: None` is a cancelled picker, sent as `null`.
    #[serde(rename = "dialog-answer")]
    DialogAnswer { id: u64, paths: Option<Vec<String>> },
    #[serde(rename = "trash-answer")]
    TrashAnswer { id: u64, ok: bool },
    /// The shell could not do what request `id` asked; the sidecar takes it as a cancel.
    #[serde(rename = "error")]
    Error { id: u64, message: String },
    #[serde(rename = "notification-click")]
    NotificationClick { id: u64 },
    /// Notification `id` will report no click: it went away without one, or
    /// this OS does not report clicks. The sidecar drops its handler.
    #[serde(rename = "notification-closed")]
    NotificationClosed { id: u64 },
    #[serde(rename = "menu-click")]
    MenuClick { id: String },
    #[serde(rename = "theme")]
    Theme { dark: bool },
    #[serde(rename = "open-url")]
    OpenUrl { url: String },
    #[serde(rename = "second-launch")]
    SecondLaunch { argv: Vec<String>, cwd: String },
}

// ---------------------------------------------------------------------------
// Held closes

/// How long a held OS close waits for the sidecar's `close-answer` before a
/// close requested again may go through, if the sidecar has sent nothing at
/// all in that time. A sidecar that cannot answer (one that took the shell for
/// one that never said hello, or one that is stuck) must not leave a window
/// that cannot close. A sidecar that is alive but slow keeps its veto.
pub const CLOSE_ANSWER_WAIT: Duration = Duration::from_secs(10);

/// An OS close the shell is holding: when it was first reported, and when last.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeldClose {
    pub first: Instant,
    pub last: Instant,
}

#[derive(Debug, PartialEq)]
pub enum CloseDecision {
    /// Hold the close, and remember this hold.
    Hold(HeldClose),
    /// Let the OS close go through.
    GoThrough,
}

/// Whether an OS close requested `now` is held again or goes through, given
/// the hold so far and when the sidecar last wrote any line (`heard`).
///
/// It goes through only when the hold began at least [`CLOSE_ANSWER_WAIT`]
/// ago and the sidecar has written nothing since. A hold whose last report is
/// older than twice the wait is stale (the user left it) and starts over, so
/// an old entry cannot let a fresh click straight through.
pub fn close_decision(
    held: Option<HeldClose>,
    heard: Option<Instant>,
    now: Instant,
) -> CloseDecision {
    let fresh = HeldClose {
        first: now,
        last: now,
    };
    let Some(held) = held else {
        return CloseDecision::Hold(fresh);
    };
    if now.duration_since(held.last) >= CLOSE_ANSWER_WAIT * 2 {
        return CloseDecision::Hold(fresh);
    }
    let silent = heard.is_none_or(|heard| heard < held.first);
    if silent && now.duration_since(held.first) >= CLOSE_ANSWER_WAIT {
        return CloseDecision::GoThrough;
    }
    CloseDecision::Hold(HeldClose {
        first: held.first,
        last: now,
    })
}

/// One line for the sidecar's stdin, newline included.
pub fn encode(message: &ShellMessage) -> String {
    let mut line = serde_json::to_string(message).expect("shell messages always serialise");
    line.push('\n');
    line
}

// ---------------------------------------------------------------------------
// Reading the sidecar's stdout

/// What one line of the sidecar's stdout is.
#[derive(Debug, PartialEq)]
pub enum SidecarLine<'a> {
    /// Not a protocol line: the sidecar's own logging.
    Log(&'a str),
    Message(SidecarMessage),
    /// A message of a newer protocol. `id` is set when it asked for an answer.
    Unknown {
        op: String,
        id: Option<u64>,
    },
    /// A known message with fields that do not fit it, or not JSON at all. `id`
    /// is set when the payload is a JSON object with a numeric `id`, so the
    /// request can still be answered (with `error`) rather than left waiting.
    Malformed {
        id: Option<u64>,
        error: String,
    },
}

pub fn decode_sidecar_line(line: &str) -> SidecarLine<'_> {
    let Some(payload) = line.strip_prefix(PREFIX) else {
        return SidecarLine::Log(line);
    };
    let value: serde_json::Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return SidecarLine::Malformed {
                id: None,
                error: error.to_string(),
            }
        }
    };
    let id = value.get("id").and_then(|id| id.as_u64());
    let op = value
        .get("op")
        .and_then(|op| op.as_str())
        .map(str::to_owned);
    match op {
        Some(op) if !SIDECAR_OPS.contains(&op.as_str()) => SidecarLine::Unknown { id, op },
        _ => match serde_json::from_value::<SidecarMessage>(value) {
            Ok(message) => SidecarLine::Message(message),
            Err(error) => SidecarLine::Malformed {
                id,
                error: error.to_string(),
            },
        },
    }
}

/// The answer to a message this shell does not know: an `error` for a request,
/// which the sidecar takes as a cancel; nothing for a notice.
pub fn answer_unknown(op: &str, id: Option<u64>) -> Option<ShellMessage> {
    id.map(|id| ShellMessage::Error {
        id,
        message: format!("this shell does not know '{op}'"),
    })
}

/// The answer to a message this shell could not read: an `error` when it named
/// an `id`, so a request the sidecar is waiting on is settled as a cancel
/// rather than left open; nothing otherwise.
pub fn answer_malformed(id: Option<u64>, error: &str) -> Option<ShellMessage> {
    id.map(|id| ShellMessage::Error {
        id,
        message: format!("this shell could not read the request: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(line: &str) -> SidecarMessage {
        match decode_sidecar_line(line) {
            SidecarLine::Message(message) => message,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn reads_the_sidecar_messages_it_sends() {
        assert_eq!(
            message(r#"@tauri-shell {"op":"hello","protocol":2}"#),
            SidecarMessage::Hello { protocol: 2 }
        );
        let confirm = message(
            r#"@tauri-shell {"op":"confirm","id":4,"winId":1,"type":"warning","message":"Keep running schedules after Copse closes?","buttons":["Keep running","Cancel"],"defaultId":1,"cancelId":1}"#,
        );
        let SidecarMessage::Confirm(confirm) = confirm else {
            panic!("not a confirm")
        };
        assert_eq!(confirm.buttons, ["Keep running", "Cancel"]);
        assert_eq!(confirm.cancel_id, 1);
        assert_eq!(
            message(
                r#"@tauri-shell {"op":"open-dialog","id":5,"winId":1,"directory":true,"multiple":false,"filters":[]}"#
            ),
            SidecarMessage::OpenDialog {
                id: 5,
                win_id: 1,
                title: None,
                default_path: None,
                directory: true,
                multiple: false,
                filters: vec![],
            }
        );
        assert_eq!(
            message(
                r#"@tauri-shell {"op":"menu","items":[{"id":"m.0","label":"File","enabled":true,"items":[{"separator":true}]}]}"#
            ),
            SidecarMessage::Menu {
                items: vec![MenuEntry::Item {
                    id: "m.0".into(),
                    label: "File".into(),
                    enabled: true,
                    accelerator: None,
                    role: None,
                    about: None,
                    items: Some(vec![MenuEntry::Separator { separator: true }]),
                }],
            }
        );
        assert_eq!(
            message(r#"@tauri-shell {"op":"close-answer","winId":2,"close":false}"#),
            SidecarMessage::CloseAnswer {
                win_id: 2,
                close: false
            }
        );
    }

    #[test]
    fn reads_a_menu_entry_role() {
        assert_eq!(
            message(
                r#"@tauri-shell {"op":"menu","items":[{"id":"m.1","label":"Edit","enabled":true,"items":[{"id":"m.1.0","label":"Copy","enabled":true,"role":"copy"},{"id":"m.1.1","label":"Shiny","enabled":true,"role":"sparkle"}]}]}"#
            ),
            SidecarMessage::Menu {
                items: vec![MenuEntry::Item {
                    id: "m.1".into(),
                    label: "Edit".into(),
                    enabled: true,
                    accelerator: None,
                    role: None,
                    about: None,
                    items: Some(vec![
                        MenuEntry::Item {
                            id: "m.1.0".into(),
                            label: "Copy".into(),
                            enabled: true,
                            accelerator: None,
                            role: Some("copy".into()),
                            about: None,
                            items: None,
                        },
                        // A role this shell does not know still parses.
                        MenuEntry::Item {
                            id: "m.1.1".into(),
                            label: "Shiny".into(),
                            enabled: true,
                            accelerator: None,
                            role: Some("sparkle".into()),
                            about: None,
                            items: None,
                        },
                    ]),
                }],
            }
        );
    }

    #[test]
    fn reads_the_app_the_about_entry_names() {
        assert_eq!(
            message(
                r#"@tauri-shell {"op":"menu","items":[{"id":"m.0.0","label":"About Copse","enabled":true,"role":"about","about":{"name":"Copse","version":"1.4.0"}}]}"#
            ),
            SidecarMessage::Menu {
                items: vec![MenuEntry::Item {
                    id: "m.0.0".into(),
                    label: "About Copse".into(),
                    enabled: true,
                    accelerator: None,
                    role: Some("about".into()),
                    about: Some(AboutApp {
                        name: "Copse".into(),
                        version: "1.4.0".into(),
                    }),
                    items: None,
                }],
            }
        );
    }

    #[test]
    fn draws_a_role_natively_where_the_os_has_it() {
        use MenuRolePlan::{Native, Omit, Plain};
        let plan = |role: &str, os: &str| menu_role_plan(Some(role), os);
        assert_eq!(menu_role_plan(None, "linux"), Plain);
        assert_eq!(plan("sparkle", "macos"), Plain);

        assert_eq!(plan("copy", "linux"), Native(MenuRole::Copy));
        assert_eq!(plan("selectAll", "windows"), Native(MenuRole::SelectAll));
        assert_eq!(plan("undo", "windows"), Native(MenuRole::Undo));
        assert_eq!(plan("front", "macos"), Native(MenuRole::Front));
        assert_eq!(
            plan("togglefullscreen", "macos"),
            Native(MenuRole::ToggleFullscreen)
        );

        // No OS item, but the sidecar runs it on a click.
        assert_eq!(plan("minimize", "linux"), Plain);
        assert_eq!(plan("zoom", "linux"), Plain);
        assert_eq!(plan("minimize", "windows"), Native(MenuRole::Minimize));

        // No OS item and nothing to run: left out rather than inert.
        assert_eq!(plan("undo", "linux"), Omit);
        assert_eq!(plan("togglefullscreen", "windows"), Omit);
        assert_eq!(plan("services", "windows"), Omit);
    }

    #[test]
    fn writes_no_role_for_a_plain_entry() {
        let entry = MenuEntry::Item {
            id: "m.0".into(),
            label: "File".into(),
            enabled: true,
            accelerator: None,
            role: None,
            about: None,
            items: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("role"), "{json}");
    }

    #[test]
    fn passes_logging_through_and_tells_unknown_from_malformed() {
        assert_eq!(
            decode_sidecar_line("[turn-host] started pid 7"),
            SidecarLine::Log("[turn-host] started pid 7")
        );
        assert_eq!(
            decode_sidecar_line(r#"@tauri-shell {"op":"print","id":9}"#),
            SidecarLine::Unknown {
                op: "print".into(),
                id: Some(9)
            }
        );
        assert!(matches!(
            decode_sidecar_line(r#"@tauri-shell {"op":"confirm","id":1}"#),
            SidecarLine::Malformed { id: Some(1), .. }
        ));
        assert!(matches!(
            decode_sidecar_line("@tauri-shell not json"),
            SidecarLine::Malformed { id: None, .. }
        ));
    }

    #[test]
    fn answers_an_unknown_request_with_an_error_and_ignores_an_unknown_notice() {
        assert_eq!(
            answer_unknown("print", Some(9)),
            Some(ShellMessage::Error {
                id: 9,
                message: "this shell does not know 'print'".into()
            })
        );
        assert_eq!(answer_unknown("badge", None), None);
    }

    #[test]
    fn answers_a_malformed_request_with_an_error_so_it_does_not_hang() {
        let SidecarLine::Malformed { id, error } = decode_sidecar_line(
            r#"@tauri-shell {"op":"confirm","id":12,"winId":1,"buttons":"not a list"}"#,
        ) else {
            panic!("expected a malformed line")
        };
        assert_eq!(id, Some(12));
        assert!(matches!(
            answer_malformed(id, &error),
            Some(ShellMessage::Error { id: 12, .. })
        ));
        // A malformed notice, or a request whose id is not a number, has no one to answer.
        for line in [
            r#"@tauri-shell {"op":"menu","items":"nope"}"#,
            r#"@tauri-shell {"op":"trash","id":"7"}"#,
        ] {
            let SidecarLine::Malformed { id, error } = decode_sidecar_line(line) else {
                panic!("expected a malformed line: {line}")
            };
            assert_eq!(answer_malformed(id, &error), None);
        }
    }

    #[test]
    fn checks_the_sidecar_speaks_this_version() {
        assert!(speaks_this_protocol(PROTOCOL_VERSION));
        assert!(!speaks_this_protocol(1));
        assert!(!speaks_this_protocol(PROTOCOL_VERSION + 1));
    }

    #[test]
    fn answers_a_dialog_with_the_button_pressed_and_cancel_for_anything_else() {
        let confirm = Confirm {
            id: 3,
            win_id: 1,
            kind: "warning".into(),
            title: None,
            message: "Send my keys?".into(),
            detail: None,
            buttons: vec!["Send my keys".into(), "Cancel".into()],
            default_id: 1,
            cancel_id: 1,
        };
        assert_eq!(
            confirm.answer(Some(0)),
            ShellMessage::ConfirmAnswer { id: 3, response: 0 }
        );
        for pressed in [None, Some(2), Some(usize::MAX)] {
            assert_eq!(
                confirm.answer(pressed),
                ShellMessage::ConfirmAnswer { id: 3, response: 1 }
            );
        }
    }

    fn confirm(buttons: &[&str], default_id: usize, cancel_id: usize) -> Confirm {
        Confirm {
            id: 8,
            win_id: 1,
            kind: "warning".into(),
            title: None,
            message: "Send my keys?".into(),
            detail: None,
            buttons: buttons.iter().map(|label| label.to_string()).collect(),
            default_id,
            cancel_id,
        }
    }

    #[test]
    fn puts_the_default_button_where_return_presses_it() {
        // confirmNativeAction's pages: Deny is both default and cancel, so
        // Return must deny, never "Save provider".
        let page = confirm(&["Deny", "Save provider"], 0, 0);
        let layout = page.layout().expect("two buttons can be shown");
        assert_eq!(
            layout.buttons,
            DialogButtons::Two("Deny".into(), "Save provider".into())
        );
        // "Keep running" with Cancel as default and cancel: Cancel goes first.
        let keep = confirm(&["Keep running", "Cancel"], 1, 1);
        let layout = keep.layout().expect("two buttons can be shown");
        assert_eq!(
            layout.buttons,
            DialogButtons::Two("Cancel".into(), "Keep running".into())
        );
        // A dialog that does default to its approve button keeps Electron's choice.
        let open = confirm(&["Cancel", "Open"], 1, 0);
        assert_eq!(open.layout().expect("shown").default_label(), "Open");
        // A defaultId that is not a button falls back to the cancel button.
        let stray = confirm(&["Keep", "Discard", "Cancel"], 7, 2);
        let layout = stray.layout().expect("three buttons can be shown");
        assert_eq!(
            layout.buttons,
            DialogButtons::Three("Cancel".into(), "Keep".into(), "Discard".into())
        );
    }

    #[test]
    fn never_puts_an_approve_button_first_when_the_default_is_cancel() {
        let labels = ["Approve", "Deny", "Send my keys"];
        for count in 1..=3 {
            for cancel in 0..count {
                let dialog = confirm(&labels[..count], cancel, cancel);
                let layout = dialog.layout().expect("one to three buttons can be shown");
                assert_eq!(
                    layout.default_label(),
                    labels[cancel],
                    "{count} buttons, cancel {cancel}: Return must press the cancel button"
                );
                let first = match &layout.buttons {
                    DialogButtons::One(first)
                    | DialogButtons::Two(first, _)
                    | DialogButtons::Three(first, _, _) => first.clone(),
                };
                assert_eq!(
                    dialog.answer(layout.pressed(&DialogPress::Custom(first))),
                    ShellMessage::ConfirmAnswer {
                        id: 8,
                        response: cancel
                    }
                );
            }
        }
    }

    #[test]
    fn maps_a_pressed_label_back_and_answers_cancel_for_a_dismissal() {
        let dialog = confirm(&["Keep running", "Cancel"], 1, 1);
        let layout = dialog.layout().expect("two buttons can be shown");
        assert_eq!(
            layout.pressed(&DialogPress::Custom("Keep running".into())),
            Some(0)
        );
        assert_eq!(
            layout.pressed(&DialogPress::Custom("Cancel".into())),
            Some(1)
        );
        // Esc, closing the dialog or a failure report no label: always the cancel button.
        for press in [
            DialogPress::Ok,
            DialogPress::Yes,
            DialogPress::No,
            DialogPress::Cancel,
            DialogPress::Custom("Keep Running".into()),
        ] {
            assert_eq!(layout.pressed(&press), None, "{press:?}");
            assert_eq!(
                dialog.answer(layout.pressed(&press)),
                ShellMessage::ConfirmAnswer { id: 8, response: 1 }
            );
        }
    }

    #[test]
    fn refuses_to_show_a_dialog_it_cannot_show_faithfully() {
        assert_eq!(confirm(&[], 0, 0).layout(), None);
        assert_eq!(confirm(&["A", "B", "C", "D"], 3, 3).layout(), None);
        assert_eq!(confirm(&["OK", "Cancel"], 1, 2).layout(), None);
        assert_eq!(confirm(&["Yes", "Yes", "Cancel"], 2, 2).layout(), None);
    }

    fn after(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn lets_a_close_through_only_when_the_sidecar_has_been_silent_for_the_wait() {
        let start = Instant::now();
        let CloseDecision::Hold(held) = close_decision(None, None, start) else {
            panic!("the first close is held")
        };
        // Clicked again before the wait: still held, however silent the sidecar.
        assert!(matches!(
            close_decision(Some(held), None, after(start, 3)),
            CloseDecision::Hold(_)
        ));
        // After the wait, with nothing from the sidecar since the hold began: through.
        assert_eq!(
            close_decision(Some(held), None, after(start, 11)),
            CloseDecision::GoThrough
        );
        // A line heard only before the hold began does not count.
        let CloseDecision::Hold(later_hold) = close_decision(None, None, after(start, 1)) else {
            panic!("the first close is held")
        };
        assert_eq!(
            close_decision(Some(later_hold), Some(start), after(start, 12)),
            CloseDecision::GoThrough
        );
    }

    #[test]
    fn keeps_the_veto_of_a_sidecar_that_is_alive_but_slow() {
        let start = Instant::now();
        let held = HeldClose {
            first: start,
            last: after(start, 8),
        };
        assert!(matches!(
            close_decision(Some(held), Some(after(start, 5)), after(start, 12)),
            CloseDecision::Hold(HeldClose { first, .. }) if first == start
        ));
    }

    #[test]
    fn starts_a_stale_hold_over_rather_than_letting_a_fresh_click_through() {
        let start = Instant::now();
        let held = HeldClose {
            first: start,
            last: start,
        };
        assert_eq!(
            close_decision(Some(held), None, after(start, 25)),
            CloseDecision::Hold(HeldClose {
                first: after(start, 25),
                last: after(start, 25),
            })
        );
    }

    #[test]
    fn writes_the_lines_the_sidecar_reads() {
        assert_eq!(
            encode(&ShellMessage::Hello {
                protocol: PROTOCOL_VERSION
            }),
            "{\"op\":\"hello\",\"protocol\":2}\n"
        );
        assert_eq!(
            encode(&ShellMessage::DialogAnswer { id: 6, paths: None }),
            "{\"op\":\"dialog-answer\",\"id\":6,\"paths\":null}\n"
        );
        assert_eq!(
            encode(&ShellMessage::WindowEvent {
                win_id: 1,
                event: "close-requested".into()
            }),
            "{\"op\":\"window-event\",\"winId\":1,\"event\":\"close-requested\"}\n"
        );
        assert_eq!(
            encode(&ShellMessage::SecondLaunch {
                argv: vec!["copse://thread/1".into()],
                cwd: "/".into()
            }),
            "{\"op\":\"second-launch\",\"argv\":[\"copse://thread/1\"],\"cwd\":\"/\"}\n"
        );
        assert_eq!(
            encode(&ShellMessage::NotificationClosed { id: 4 }),
            "{\"op\":\"notification-closed\",\"id\":4}\n"
        );
    }
}
