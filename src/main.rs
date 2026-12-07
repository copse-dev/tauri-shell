// The Tauri + Servo shell.
//
// This process owns the OS windows (rendered by Servo via tauri-runtime-servo)
// and nothing else. The application runs in a Node sidecar this spawns, which
// asks for windows over a stdio line protocol; the renderer talks to the
// sidecar directly, however that sidecar chooses to arrange it. See README.md
// for the protocol.
//
// Nothing about the hosted app is compiled in. The frontend is read off disk
// at runtime through a registered URI scheme rather than baked into the
// binary by `tauri_build`, which is what lets one published binary serve any
// app — and what lets this repository build it, on free public-runner minutes,
// for a private repository to consume.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod native;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use native::{window_label, Line};
use tauri::utils::config::Color;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_shell_protocol::{
    answer_malformed, answer_unknown, decode_sidecar_line, ShellMessage, SidecarLine,
    SidecarMessage, PREFIX,
};

#[cfg(all(feature = "servo", feature = "system-webview"))]
compile_error!("choose one engine: the `servo` feature or `system-webview`, not both");
#[cfg(not(any(feature = "servo", feature = "system-webview")))]
compile_error!("choose an engine: the `servo` feature (the default) or `system-webview`");

/// The runtime the shell's windows use. Named for Servo, the default engine;
/// the `system-webview` build puts the OS's webview (wry) behind the same name.
#[cfg(feature = "servo")]
type ServoRuntime = tauri_runtime_servo::Servo<tauri::EventLoopMessage>;
#[cfg(feature = "system-webview")]
type ServoRuntime = tauri::Wry;

/// `#rrggbb` / `#rgb` as the sidecar sends it, to a Tauri colour. Returns None
/// for anything unparseable so a malformed value simply leaves the default.
fn parse_hex_color(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#')?;
    let (r, g, b) = match hex.len() {
        3 => {
            let digit = |i: usize| u8::from_str_radix(&hex[i..i + 1].repeat(2), 16).ok();
            (digit(0)?, digit(1)?, digit(2)?)
        }
        6 => {
            let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            (byte(0)?, byte(2)?, byte(4)?)
        }
        _ => return None,
    };
    Some(Color(r, g, b, 255))
}

#[allow(clippy::too_many_arguments)]
fn create_window(
    handle: &AppHandle<ServoRuntime>,
    line: &Arc<Line>,
    win_id: u64,
    url: String,
    width: Option<f64>,
    height: Option<f64>,
    min_width: Option<f64>,
    min_height: Option<f64>,
    title: Option<String>,
    show: Option<bool>,
    background_color: Option<String>,
) {
    // `<scheme>://localhost/<url>` rather than WebviewUrl::App: App resolves
    // against the store `tauri_build` embeds at compile time, which is exactly
    // the coupling this binary exists to avoid. The sidecar still sends the
    // same relative URL it always did — `index.html?winId=1&...` — so the
    // protocol is unchanged.
    let app_url: tauri::Url = match format!("{}://localhost/{url}", scheme()).parse() {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[shell] window {win_id} has an unusable url '{url}': {error}");
            return;
        }
    };
    let mut builder = WebviewWindowBuilder::new(
        handle,
        window_label(win_id),
        WebviewUrl::CustomProtocol(app_url),
    )
    .title(title.unwrap_or_else(|| "App".to_string()))
    .inner_size(width.unwrap_or(1200.0), height.unwrap_or(800.0))
    // The sidecar mirrors Electron's hidden-then-show pattern, but an
    // unmapped GTK window has no X11 handle yet and Servo needs one to
    // create its surface — so the window is born visible.
    .visible(true);
    let _ = show;
    // Paint the native window in the app's boot theme before the webview has
    // rendered anything.
    //
    // theme-boot.js is NOT sufficient on its own, though a previous comment
    // here claimed it was. It covers the gap between first paint and app.js,
    // but not the gap before the webview's first paint at all — and in that
    // window the native surface shows its own default, which is white. Electron
    // never flashes because `backgroundColor` is set on the BrowserWindow; the
    // sidecar has always sent that value in `create-window` and this shell used
    // to drop it on the floor, since the field was not even in the struct for
    // serde to see.
    if let Some(color) = background_color.as_deref().and_then(parse_hex_color) {
        builder = builder.background_color(color);
    }
    if let (Some(w), Some(h)) = (min_width, min_height) {
        builder = builder.min_inner_size(w, h);
    }
    match builder.build() {
        Ok(window) => {
            if let Ok(theme) = window.theme() {
                line.theme(theme, false);
            }
            let line = line.clone();
            window.on_window_event(move |event| match event {
                WindowEvent::CloseRequested { api, .. } => {
                    // A sidecar of protocol 2 decides: the OS close is held
                    // until its `close-answer`, as Electron's close event lets
                    // main keep a window open. Every close is reported, so one
                    // the sidecar missed is asked again, and one that has gone
                    // unanswered for `CLOSE_ANSWER_WAIT` goes through. An older
                    // sidecar is told after the fact, as it always was.
                    if line.hold_close(win_id) {
                        api.prevent_close();
                    }
                    line.window_event(win_id, "close-requested");
                }
                WindowEvent::Destroyed => {
                    line.window_event(win_id, "closed");
                }
                WindowEvent::Focused(focused) => {
                    line.window_event(win_id, if *focused { "focus" } else { "blur" });
                }
                WindowEvent::ThemeChanged(theme) => line.theme(*theme, true),
                _ => {}
            });
        }
        Err(error) => eprintln!("[shell] failed to create window {win_id}: {error}"),
    }
}

fn handle_sidecar_message(
    handle: &AppHandle<ServoRuntime>,
    line: &Arc<Line>,
    message: SidecarMessage,
) {
    match message {
        SidecarMessage::Hello { protocol } => line.sidecar_said_hello(protocol),
        SidecarMessage::CreateWindow {
            win_id,
            url,
            width,
            height,
            min_width,
            min_height,
            title,
            show,
            background_color,
        } => {
            let handle = handle.clone();
            let line = line.clone();
            // Window creation must happen on the main thread on macOS/Windows.
            let _ = handle.clone().run_on_main_thread(move || {
                create_window(
                    &handle,
                    &line,
                    win_id,
                    url,
                    width,
                    height,
                    min_width,
                    min_height,
                    title,
                    show,
                    background_color,
                );
            });
        }
        SidecarMessage::Window { win_id, action } => {
            let handle = handle.clone();
            let _ = handle.clone().run_on_main_thread(move || {
                let Some(window) = handle.get_webview_window(&window_label(win_id)) else {
                    return;
                };
                let result = match action.as_str() {
                    "show" => window.show(),
                    "hide" => window.hide(),
                    "focus" => window.set_focus(),
                    "close" => window.destroy(),
                    "maximize" => window.maximize(),
                    "minimize" => window.minimize(),
                    other => {
                        eprintln!("[shell] unknown window action '{other}'");
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    eprintln!("[shell] window action '{action}' failed: {error}");
                }
            });
        }
        SidecarMessage::Confirm(confirm) => native::confirm(handle, line, confirm),
        SidecarMessage::OpenDialog {
            id,
            win_id,
            title,
            default_path,
            directory,
            multiple,
            filters,
        } => native::open_dialog(
            handle,
            line,
            id,
            win_id,
            title,
            default_path,
            directory,
            multiple,
            filters,
        ),
        SidecarMessage::SaveDialog {
            id,
            win_id,
            title,
            default_path,
            filters,
        } => native::save_dialog(handle, line, id, win_id, title, default_path, filters),
        SidecarMessage::Notify { id, title, body } => {
            native::notify(line, app_name(), id, title, body)
        }
        SidecarMessage::Menu { items } => {
            if let Err(error) = native::set_menu(handle, &items) {
                eprintln!("[shell] could not set the app menu: {error}");
            }
        }
        SidecarMessage::Trash { id, path } => native::trash(line, id, path),
        SidecarMessage::CloseAnswer { win_id, close } => {
            native::close_answer(handle, line, win_id, close)
        }
    }
}

/// The name the operating system shows for this process — on macOS, the
/// application menu at the top left, next to the Apple logo.
///
/// Baked at compile time from `productName` in tauri.conf.json, which for a
/// shell that is meant to host somebody else's application is the wrong
/// answer: it says "Tauri Shell" while the windows say whatever the app named
/// them. Tauri exposes the package info mutably before the app is built, and
/// `Menu::default` reads the name from there, so the host can correct it.
fn app_name() -> Option<String> {
    let configured = std::env::var("TAURI_SHELL_APP_NAME").unwrap_or_default();
    let configured = configured.trim();
    if configured.is_empty() {
        None
    } else {
        Some(configured.to_string())
    }
}

/// The URI scheme the frontend is served under, and therefore the page's
/// origin.
///
/// A runtime parameter because the origin is the host application's business:
/// it is what CSP `'self'` resolves to and what any origin-scoped storage is
/// keyed by, so an app that wants its own should have it. Validated rather
/// than trusted — a scheme with a `:` or a slash in it would silently produce
/// a URL that resolves somewhere else entirely.
fn scheme() -> String {
    let configured = std::env::var("TAURI_SHELL_SCHEME").unwrap_or_default();
    let configured = configured.trim();
    if configured.is_empty() {
        return "app".to_string();
    }
    let valid = configured
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && configured
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.');
    if valid {
        configured.to_string()
    } else {
        eprintln!("[shell] ignoring unusable TAURI_SHELL_SCHEME '{configured}'; using 'app'");
        "app".to_string()
    }
}

/// The directory the configured scheme serves.
///
/// `TAURI_SHELL_FRONTEND_DIR` when set; otherwise `dist/renderer` relative to the
/// working directory, which is the layout the sidecar's own build produces.
/// Deliberately not fatal when missing: the shell still starts, every request
/// 404s, and the log says which directory it looked in — which is a far
/// clearer failure than a blank window.
fn frontend_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("TAURI_SHELL_FRONTEND_DIR") {
        return PathBuf::from(explicit);
    }
    PathBuf::from("dist/renderer")
}

fn content_type_for(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html",
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("map") => "application/json",
        _ => "application/octet-stream",
    }
}

/// The path a `<scheme>://localhost/<path>?<query>` request asks for, rejected if
/// it tries to climb out of the frontend directory.
///
/// The scheme is same-origin to the page, so anything the page can reach can
/// name a path here; `..` is refused rather than normalised so a traversal is
/// a 404 in the log rather than a silent read of an arbitrary file.
fn request_path(uri: &str) -> Option<String> {
    let after_scheme = uri.split_once("://")?.1;
    let path = after_scheme.split_once('/').map_or("", |(_, rest)| rest);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let path = if path.is_empty() { "index.html" } else { path };
    if path
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return None;
    }
    Some(path.to_string())
}

/// Locate the sidecar's entry point.
///
/// `TAURI_SHELL_SIDECAR_ENTRY` wins when set, and a host that knows where its
/// own build output went should set it. The fallback is `dist/sidecar/index.js`
/// relative to the working directory, which pairs with the frontend's
/// `dist/renderer` default rather than describing anyone's repository layout.
///
/// It used to guess at one — `../dist/sidecar/index.js`, plus a walk three
/// parents up from the executable, both of which assumed the binary lived in
/// `tauri-shell/target/release/` inside the application's own checkout. A
/// downloaded binary lives in a cache directory, or inside an `.app` bundle,
/// and those guesses resolve to paths nobody has ever had. Better to try the
/// one honest default and say plainly what was missing.
fn sidecar_entry() -> std::io::Result<PathBuf> {
    if let Ok(explicit) = std::env::var("TAURI_SHELL_SIDECAR_ENTRY") {
        return Ok(PathBuf::from(explicit));
    }
    let default = PathBuf::from("dist/sidecar/index.js");
    if default.exists() {
        return Ok(default);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!(
            "no sidecar entry point: {} does not exist relative to {}. \
             Point TAURI_SHELL_SIDECAR_ENTRY at your bundled sidecar.",
            default.display(),
            std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|_| "the working directory".to_string()),
        ),
    ))
}

/// How long to wait for the sidecar's first `create-window` before assuming
/// the two ends disagree.
///
/// The failure this catches is silent by construction: the sidecar decides
/// whether a shell is attached by looking for `TAURI_SHELL=1`, and reads
/// protocol lines by their prefix. Get either wrong — an old sidecar, a
/// renamed variable — and it simply never asks for a window. Nothing errors;
/// there is just no application. Worth a line in the log rather than a
/// mystery.
const FIRST_WINDOW_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Starts the sidecar and says hello on its stdin before anything else.
///
/// It runs from the setup hook, after the plugins: the single-instance plugin
/// ends a second launch during plugin setup, and a sidecar started before that
/// would be left running with nobody on its line. Nothing reaches the sidecar
/// before this hello, and the reader starts only after it is written.
fn spawn_sidecar(line: &Line) -> std::io::Result<Child> {
    let node = std::env::var("TAURI_SHELL_SIDECAR_NODE").unwrap_or_else(|_| "node".to_string());
    let entry = sidecar_entry()?;
    let mut child = Command::new(node)
        .arg(entry)
        .env("TAURI_SHELL", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    line.attach(child.stdin.take().expect("sidecar stdin is piped"));
    Ok(child)
}

fn read_sidecar(
    handle: AppHandle<ServoRuntime>,
    mut child: Child,
    line: Arc<Line>,
    alive: Arc<AtomicBool>,
) {
    let stdout = child.stdout.take().expect("sidecar stdout is piped");

    let asked_for_a_window = Arc::new(AtomicBool::new(false));
    let watchdog = asked_for_a_window.clone();
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_WINDOW_GRACE);
        if !watchdog.load(Ordering::SeqCst) {
            eprintln!(
                "[shell] the sidecar has not asked for a window in {}s. It may not \
                 have recognised this shell: it looks for TAURI_SHELL=1 in its \
                 environment and for protocol lines prefixed '{PREFIX}'.",
                FIRST_WINDOW_GRACE.as_secs()
            );
        }
    });

    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            // Bytes, decoded lossily: one line of the sidecar's logging that is
            // not UTF-8 must not end the reader, and with it the shell.
            bytes.clear();
            match reader.read_until(b'\n', &mut bytes) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    eprintln!("[shell] reading the sidecar's stdout failed: {error}");
                    break;
                }
            }
            let decoded = String::from_utf8_lossy(&bytes);
            let text = decoded.trim_end_matches(['\n', '\r']);
            line.heard_from_sidecar();
            match decode_sidecar_line(text) {
                SidecarLine::Log(log) => println!("[sidecar] {log}"),
                SidecarLine::Message(message) => {
                    if matches!(message, SidecarMessage::CreateWindow { .. }) {
                        asked_for_a_window.store(true, Ordering::SeqCst);
                    }
                    handle_sidecar_message(&handle, &line, message)
                }
                // A newer sidecar's request, or one this shell cannot read, is
                // answered with `error` when it has an id, which the sidecar
                // takes as a cancel, so nothing waits on it forever.
                SidecarLine::Unknown { op, id } => {
                    eprintln!("[shell] unknown sidecar message '{op}'");
                    if let Some(answer) = answer_unknown(&op, id) {
                        line.send(&answer);
                    }
                }
                SidecarLine::Malformed { id, error } => {
                    eprintln!("[shell] bad sidecar message: {error}: {text}");
                    if let Some(answer) = answer_malformed(id, &error) {
                        line.send(&answer);
                    }
                }
            }
        }
        // Sidecar stdout closed: the app process is gone; take the shell down.
        eprintln!("[shell] sidecar exited; shutting down");
        alive.store(false, Ordering::SeqCst);
        let _ = child.wait();
        handle.exit(0);
    });
}

/// Keys the single-instance plugin, when set: a second launch with the same
/// id hands its arguments to the first (`second-launch`) and exits.
///
/// Opt-in rather than keyed on the bundle identifier, because one published
/// binary hosts any app, and one app may run one shell per profile: the
/// sidecar's own profile lock is what refuses a second client of a profile,
/// so the host sets an id per profile. Validated as a D-Bus name, which is
/// what it becomes on Linux.
fn instance_id() -> Option<String> {
    let configured = std::env::var("TAURI_SHELL_INSTANCE_ID").unwrap_or_default();
    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    let valid = configured.len() <= 64
        && configured.contains('.')
        && configured.split('.').all(|element| {
            element
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && element
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    if valid {
        Some(configured.to_string())
    } else {
        eprintln!(
            "[shell] ignoring unusable TAURI_SHELL_INSTANCE_ID '{configured}' \
             (want a reverse-DNS name such as com.example.app.profile1); \
             second launches will not be forwarded"
        );
        None
    }
}

fn main() {
    let sidecar_alive = Arc::new(AtomicBool::new(true));
    let alive_for_setup = sidecar_alive.clone();

    let root = frontend_dir();
    let scheme = scheme();
    println!(
        "[shell] serving {scheme}://localhost/ from {}",
        root.display()
    );

    // The line exists before the app does: the single-instance plugin can
    // report a second launch before the sidecar is spawned, and that launch
    // waits for the sidecar's hello rather than being dropped.
    let line = Line::new();
    let instance = instance_id();
    let builder = tauri::Builder::<ServoRuntime>::new().manage(line.clone());
    // Servo cannot read custom protocol request bodies; route Tauri's own
    // internal invokes through the postMessage bridge (the app's IPC does not
    // use Tauri invokes at all — it rides the sidecar WebSocket). The system
    // webview reads them, so it keeps Tauri's default.
    #[cfg(feature = "servo")]
    let builder = builder.invoke_system(tauri_runtime_servo::INVOKE_SYSTEM_SCRIPT);
    let mut builder = builder;
    // First, as the plugin asks: a second launch exits before anything else
    // starts, the sidecar included.
    if instance.is_some() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            if let Some(line) = app.try_state::<Arc<Line>>() {
                line.after_hello(ShellMessage::SecondLaunch { argv, cwd });
            }
        }));
    }
    // The page is granted none of these plugins' commands
    // (capabilities/frontend.json); only the shell calls them.
    let app = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .on_menu_event(|app, event| {
            if let Some(line) = app.try_state::<Arc<Line>>() {
                line.send(&ShellMessage::MenuClick {
                    id: event.id().as_ref().to_string(),
                });
            }
        })
        // The frontend, off disk. Registered rather than embedded — see the
        // note on this file. A registered custom scheme gets a tuple origin
        // and counts as potentially trustworthy on the patched engine, so the
        // page keeps CSP 'self' and the secure-context APIs it would have had
        // on tauri://localhost.
        .register_uri_scheme_protocol(scheme, move |_ctx, request| {
            let uri = request.uri().to_string();
            let Some(path) = request_path(&uri) else {
                eprintln!("[shell] refused traversal in {uri}");
                return tauri::http::Response::builder()
                    .status(403)
                    .body(Vec::new())
                    .expect("static response builds");
            };
            match fs::read(root.join(&path)) {
                Ok(body) => tauri::http::Response::builder()
                    .header("Content-Type", content_type_for(&path))
                    .body(body)
                    .expect("static response builds"),
                Err(error) => {
                    eprintln!("[shell] 404 {path}: {error}");
                    tauri::http::Response::builder()
                        .status(404)
                        .body(Vec::new())
                        .expect("static response builds")
                }
            }
        })
        .setup(move |app| {
            let child = spawn_sidecar(&line)?;
            // Links the shell was opened with, then links opened while it runs
            // (macOS reports both through the deep-link plugin). Each waits
            // for the sidecar's hello.
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    line.after_hello(ShellMessage::OpenUrl {
                        url: url.to_string(),
                    });
                }
            }
            let link_line = line.clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    link_line.after_hello(ShellMessage::OpenUrl {
                        url: url.to_string(),
                    });
                }
            });
            read_sidecar(app.handle().clone(), child, line, alive_for_setup);
            Ok(())
        })
        .build({
            let mut context = tauri::generate_context!();
            if let Some(id) = instance.as_ref() {
                // The single-instance plugin keys its socket (macOS) and D-Bus
                // name (Linux) on the identifier.
                context.config_mut().identifier = id.clone();
                println!("[shell] single instance as '{id}'");
            }
            if let Some(name) = app_name() {
                println!("[shell] presenting as '{name}'");
                context.package_info_mut().name = name;
            }
            context
        })
        .expect("error while building tauri application");

    app.run(move |_handle, event| {
        if let RunEvent::ExitRequested { api, .. } = event {
            // No windows exist until the sidecar asks for one, and windows may
            // all close while the sidecar keeps working; only a dead sidecar
            // ends the shell. That includes Cmd-Q on macOS: the quit is the
            // sidecar's to make (its menu's Quit), and there is no protocol
            // message yet to ask it, so the OS quit does nothing.
            if sidecar_alive.load(Ordering::SeqCst) {
                api.prevent_exit();
            }
        }
    });
}
