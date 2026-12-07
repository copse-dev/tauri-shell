# tauri-shell

A [Tauri](https://tauri.app/) shell rendered by [Servo](https://servo.org/)
via [`tauri-runtime-servo`](https://github.com/copse-dev/tauri-runtime-servo),
which owns OS windows and nothing else. The application it hosts runs as a
Node **sidecar** this process spawns; the frontend it renders is read off disk
at runtime.

Neither is compiled in, and that is the whole point. One published binary
serves any app that speaks the protocol below — so the engine is built once,
here, on a public repository's free runner minutes, and consumed everywhere
else as a download rather than a 20-minute compile.

## Using a release

```bash
TAURI_SHELL_FRONTEND_DIR=path/to/dist/renderer \
TAURI_SHELL_SIDECAR_ENTRY=path/to/dist/sidecar/index.js \
  ./tauri-shell
```

| variable | default | meaning |
| -------- | ------- | ------- |
| `TAURI_SHELL_FRONTEND_DIR` | `dist/renderer` | directory served at `<scheme>://localhost/` |
| `TAURI_SHELL_SIDECAR_ENTRY` | `dist/sidecar/index.js` | the sidecar's entry point |
| `TAURI_SHELL_SIDECAR_NODE` | `node` | the node binary to spawn it with |
| `TAURI_SHELL_SCHEME` | `app` | the scheme the frontend is served under |
| `TAURI_SHELL_APP_NAME` | `Tauri Shell` | tauri's default menu and Linux desktop integration |
| `TAURI_SHELL_INSTANCE_ID` | unset | keys the single-instance plugin; unset, second launches are not forwarded |

The sidecar is spawned with `TAURI_SHELL=1` in its environment, so it can tell
it is running under this shell rather than under Electron.

### Naming the application on macOS

`TAURI_SHELL_APP_NAME` sets the name tauri uses for its own default menu and,
on Linux, for desktop integration. It does **not** reach the macOS application
menu — the one at the top left, beside the Apple logo — and it is worth being
explicit about why, because it looks as though it should.

`tauri_build` embeds an Info.plist in the executable's `__TEXT,__info_plist`
section with `CFBundleName` taken from this crate's `productName`, and AppKit
reads that for the application menu before any of this code runs. So a bare
shell binary calls itself "Tauri Shell" whatever its windows are titled, and no
runtime setting can reach it: mutating tauri's package info changes a different
menu, and renaming the executable loses to the embedded section.

The fix is a bundle, and it belongs to the host rather than here. Launched from
inside an `.app`, that bundle's Info.plist wins:

```
YourApp.app/
  Contents/
    Info.plist          # CFBundleName, CFBundleIdentifier, your icon
    MacOS/tauri-shell   # this binary, unmodified
```

Give it your own `CFBundleIdentifier` rather than reusing another app's: macOS
keys permission grants and saved window state off it. The wrapper is yours, the
executable inside it stays generic — which is this whole arrangement in
miniature.

The scheme is configurable because it *is* the page's origin: it decides what
CSP `'self'` resolves to and what origin-scoped storage is keyed by, so an
application that wants its own should have it. Anything that is not a legal
scheme is refused with a log line rather than quietly producing a URL that
resolves somewhere unexpected.

## The protocol

Line-oriented JSON over the sidecar's stdio. Every protocol line is prefixed
`@tauri-shell `; anything else on stdout is passed through as sidecar logging,
so a sidecar can print freely without corrupting the channel.

**Sidecar → shell**

```jsonc
{"op":"create-window","winId":1,"url":"index.html?winId=1",
 "width":1200,"height":800,"minWidth":800,"minHeight":600,
 "title":"App","show":false,"backgroundColor":"#1e1e1e"}

{"op":"window","winId":1,"action":"show"}
// show | hide | focus | close | maximize | minimize
```

`url` is resolved against `<scheme>://localhost/`, so it is whatever path the
frontend directory holds, plus any query the sidecar wants the page to see.

**Shell → sidecar**

```jsonc
{"op":"window-event","winId":1,"event":"focus"}
// close-requested | closed | focus | blur
```

The shell knows nothing beyond this. How the renderer reaches the sidecar —
a loopback WebSocket, in the case this was extracted from — is the sidecar's
business, arranged through the query string it puts in `url`.

The shell exits when the sidecar's stdout closes. Windows closing does not end
it: an app may legitimately have none for a while.

Both ends of this are easy to get half-right, and the failure is silent — a
sidecar that does not see `TAURI_SHELL=1`, or does not use the prefix above,
simply never asks for a window, and you get a process that starts and shows
nothing. So the shell says so if no `create-window` arrives within fifteen
seconds.

## Protocol 2: the native pieces

Version 2 of the line moves the native pieces around a window into the shell:
message boxes, file pickers, notifications, the app menu, the trash, the OS
theme and links. It is defined, with its codec, in [`protocol/`](protocol/), a
crate of its own so it builds and tests without Servo. The shell's side of it
is [`src/native.rs`](src/native.rs). The shell writes its `hello` as the
first line on the sidecar's stdin, when it spawns the sidecar.

Both ends open with `hello` and the version they speak:

```jsonc
{"op":"hello","protocol":2}
```

A sidecar treats a shell that never says hello, or names another version, as
one that cannot show a native dialog: every dialog it would have asked for is
answered with its cancel button. That is the point of the design. A
confirmation such as "Send my keys" is answered by the OS dialog the shell
shows and by nothing else, and anything short of the user's answer (no
window, an error, the shell going away) is a cancel.

**Sidecar → shell** (each `id` is the sidecar's, echoed in the answer)

```jsonc
{"op":"confirm","id":1,"winId":1,"type":"warning","message":"…","detail":"…",
 "buttons":["Keep running","Cancel"],"defaultId":1,"cancelId":1}
{"op":"open-dialog","id":2,"winId":1,"directory":true,"multiple":false,"filters":[]}
{"op":"save-dialog","id":3,"winId":1,"defaultPath":"/home/me/notes.md","filters":[]}
{"op":"notify","id":4,"title":"Done","body":"…"}
{"op":"menu","items":[{"id":"m.0","label":"Edit","enabled":true,"items":[{"id":"m.0.0","label":"Copy","enabled":true,"role":"copy"},{"separator":true}]}]}
{"op":"trash","id":5,"path":"/home/me/old"}
{"op":"close-answer","winId":1,"close":false}
```

**Shell → sidecar**

```jsonc
{"op":"confirm-answer","id":1,"response":0}
{"op":"dialog-answer","id":2,"paths":["/home/me/project"]}   // null: cancelled
{"op":"trash-answer","id":5,"ok":true}
{"op":"error","id":1,"message":"no display"}                // any request: a cancel
{"op":"notification-click","id":4}
{"op":"notification-closed","id":4}                         // no click will come
{"op":"menu-click","id":"m.0"}
{"op":"theme","dark":true}
{"op":"open-url","url":"copse://thread/1"}
{"op":"second-launch","argv":["…"],"cwd":"/home/me"}
```

A shell that speaks version 2 holds an OS close until `close-answer` arrives
for that window, once the sidecar has said hello with version 2. Every OS
close is reported, so a close the sidecar missed is asked again. A close
goes through without an answer only if two things hold: the hold began at
least ten seconds ago, and the sidecar has written no line at all since. A
sidecar that cannot answer can't leave a window that will not close, and
one that is alive but slow keeps its veto. A hold whose last report is more
than twenty seconds old starts over. While the sidecar
runs, the OS quit (Cmd-Q on macOS) does nothing: quitting is the sidecar's
call, made from its own menu, and protocol 2 has no message to ask it. To an older
sidecar the close is reported after the fact, as before. A message either end
does not know is ignored, or, if it carries an `id`, answered with `error`.
The same goes for a request this shell cannot read: if it has a numeric `id`,
the shell answers it with `error`, because the sidecar waits for every
answer.

How the shell shows each piece:

- **Message boxes** use rfd directly, parented to the window. The dialog
  plugin is not used here because it reports Esc as the label of whichever
  button sits in the cancel position.
  - **Return:** the `defaultId` button goes first, because Return presses the
    first button on macOS (NSAlert), Windows (task dialog) and GTK. When
    `defaultId` is not a button, the cancel button goes first.
  - **Esc and closing:** only a press, reported by its label, counts. Esc,
    closing the dialog or a failure is answered with `cancelId`. On macOS, Esc
    only works on a button titled "Cancel".
  - **Not shown:** a confirm the shell cannot show faithfully is answered
    with its cancel button without asking. That covers a window that is not
    open, more than three buttons, a `cancelId` that is not one of the
    buttons, and two buttons with the same label.
- **File pickers** also use the dialog plugin. `defaultPath` is a directory
  to start in, or a file to suggest.
- **Notifications** use `notify-rust`. On Linux a click is reported, for up
  to eight notifications at a time; each one holds a thread until it is
  dismissed. On macOS clicks are not reported, because an unbundled process
  cannot receive them. Once a notification can report no click (dismissed,
  not waited for, or on an OS without clicks), the shell sends
  `notification-closed`, and the sidecar drops its handler.
- **The app menu** replaces Tauri's menu. An entry with a `role` (`copy`,
  `undo`, `minimize`, `hide`, …) becomes the OS's own item, where the OS has
  one: Linux has only cut, copy, paste, select all and About. Elsewhere a
  `minimize` or `zoom` entry is a plain item whose click the sidecar runs,
  and any other role is left out. A role the shell does not know is a plain
  item. The sidecar sends Quit and Close as plain items and runs them itself.
  The `about` entry carries `about: {name, version}` for the About panel, which
  would otherwise name the shell and its own version.
- **Trash** uses the `trash` crate.
- **Theme** is sent at the first window and on every change.
- **Links:** the deep-link plugin reports `copse://`-style links the OS
  opens the shell with (macOS) as `open-url`. A link that arrives before the
  sidecar's hello waits for it.
- **Second launches:** with `TAURI_SHELL_INSTANCE_ID` set (a reverse-DNS
  name, one per profile), a second launch with the same id hands its
  arguments to the first as `second-launch` and exits. Like a link, it
  waits for the sidecar's hello. On Linux a link
  arrives that way, in the arguments. Without the id every launch runs, and
  the sidecar's own profile lock refuses a second client of a profile.

## The frontend gets no Tauri capabilities

[`capabilities/frontend.json`](capabilities/frontend.json) grants the page in
every window nothing: no dialog, shell, filesystem or notification
permission, so a page script can neither open a native dialog nor answer one.
The plugins the shell uses (dialog, deep link, single instance) are called by
the shell's Rust code, never by the page. `build.rs` passes the app's own
commands to tauri-build's `AppManifest` (none today), so an app command, if
one is ever added, needs a permission like any plugin command.
`protocol/tests/frontend_capabilities.rs` fails CI in any of these cases:

- a permission is added;
- `tauri.conf.json` enables another capability or `withGlobalTauri`;
- `src/` grants a capability in code;
- `src/` registers a command that `build.rs` does not list.

## Why the frontend is served, not embedded

`tauri_build` normally bakes `frontendDist` into the executable, which would
tie every build to one application. Instead the shell registers a URI scheme
at startup and serves the directory `TAURI_SHELL_FRONTEND_DIR` names.

That is not merely equivalent to the embedded path, it is equivalent *in the
ways that matter*: on the patched engine a registered custom scheme gets a
tuple origin and counts as potentially trustworthy, so the page keeps CSP
`'self'` and the secure-context APIs it would have had on `tauri://localhost`.
Verified rather than assumed, and on schemes invented for the test rather than
on `tauri://` itself: a page served this way under an enforced
`default-src 'self'` loads its own subresources on the patched engine, and is
blocked on a stock one. The fix is a property of embedder-registered schemes
as a class, which is what makes an arbitrary `TAURI_SHELL_SCHEME` safe.

Path traversal is refused rather than normalised: a request naming `..` is a
403 in the log, not a read of an arbitrary file.

## The engine

`Cargo.toml` pins the `tauri-runtime-patches` branches of the org's engine
forks by rev, and `patched-servo` is on by default. That block is the one
[`tauri-runtime-servo`](https://github.com/copse-dev/tauri-runtime-servo)
publishes under "Using a patched Servo"; its CI builds that recipe on every
change, so keep the two in step rather than editing this copy alone.

Enabling `patched-servo` against a stock libservo is a compile error rather
than a silent no-op, so the feature and the overrides cannot drift apart
unnoticed. To build against stock published libservo instead:

```bash
cargo build --release --no-default-features --features servo
```

Expect the first build to take the better part of an hour: it compiles Servo.

### The system webview, for automation

`tauri-driver` drives WebKitGTK, not Servo, so the app's windowed end-to-end
suite needs a shell on the OS's own webview. The `system-webview` feature
builds one: the same shell and protocol, with wry (WebKitGTK on Linux) in
place of Servo, and no Servo compiled at all, so it builds in minutes:

```bash
cargo build --release --no-default-features --features system-webview
```

Exactly one engine is allowed; both, or neither, is a compile error. CI
builds this one beside the Servo build, and a release attaches it on Linux as
`tauri-shell-webview-linux-x86_64.tar.gz`. It is a test build: ship Servo.

## Licence

Apache-2.0 OR MIT.
