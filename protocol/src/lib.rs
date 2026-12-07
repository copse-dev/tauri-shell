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
        items: Option<Vec<MenuEntry>>,
    },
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
    #[serde(rename = "menu-click")]
    MenuClick { id: String },
    #[serde(rename = "theme")]
    Theme { dark: bool },
    #[serde(rename = "open-url")]
    OpenUrl { url: String },
    #[serde(rename = "second-launch")]
    SecondLaunch { argv: Vec<String>, cwd: String },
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
    /// A known message with fields that do not fit it, or not JSON at all.
    Malformed(String),
}

pub fn decode_sidecar_line(line: &str) -> SidecarLine<'_> {
    let Some(payload) = line.strip_prefix(PREFIX) else {
        return SidecarLine::Log(line);
    };
    let value: serde_json::Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => return SidecarLine::Malformed(error.to_string()),
    };
    let op = value
        .get("op")
        .and_then(|op| op.as_str())
        .map(str::to_owned);
    match op {
        Some(op) if !SIDECAR_OPS.contains(&op.as_str()) => SidecarLine::Unknown {
            id: value.get("id").and_then(|id| id.as_u64()),
            op,
        },
        _ => match serde_json::from_value::<SidecarMessage>(value) {
            Ok(message) => SidecarLine::Message(message),
            Err(error) => SidecarLine::Malformed(error.to_string()),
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
            SidecarLine::Malformed(_)
        ));
        assert!(matches!(
            decode_sidecar_line("@tauri-shell not json"),
            SidecarLine::Malformed(_)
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
    }
}
