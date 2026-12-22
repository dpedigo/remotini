# Remotini

A Wayland-first RDP client for Linux, built on GTK4, libadwaita and [IronRDP](https://github.com/Devolutions/IronRDP).

On Wayland, apps can't place windows or span one window across monitors. Remotini gives each local monitor its own full-screen window, each one a monitor of the remote desktop.

## Features

- **Multi-monitor:** one window per local monitor (all of them, or the ones chosen), following the physical arrangement in full screen.
- **Live resize:** the remote desktop follows the window size.
- **Graphics pipeline** with H.264, ClearCodec and RemoteFX Progressive, falling back to classic graphics if the pipeline keeps failing.
- **UDP transport** (MS-RDPEUDP / MS-RDPEMT) for dynamic channels when the server offers it, falling back to TCP.
- **Low overhead:** little CPU and power use; graphics pause while no session window is visible.
- **Sign-in** with NLA (username and password), on the remote login screen (TLS only), or with Microsoft Entra ID in the browser.
- **Server certificates** checked against the system trust store, then trusted on first use and pinned.
- **Saved connections**, with passwords in the system keyring, and `.rdp` import and export.
- **Clipboard** (text and images) and **audio** playback. Files copied in a file manager on this computer can be pasted on the remote one, and files copied in File Explorer on the remote computer can be pasted in a file manager here (they are read from the remote computer as the file manager copies them). Files in both directions need a Wayland compositor with data-control (KDE Plasma, Sway, Hyprland; not GNOME). Files from the remote computer also need FUSE: `fusermount3` and `/dev/fuse`.
- **Microphone and camera** redirection through PipeWire, switched on and off during the session.
- **Shared folders:** local folders appear on the remote computer as drives.
- **Automatic reconnect** after a network drop, for a set time.

## Requirements

- Rust 1.95 or later.
- GTK 4.24 or later and libadwaita 1.10 or later.
- The ALSA and PipeWire libraries. A running PipeWire is needed only for the microphone and camera.
- A system keyring with the Secret Service API (KWallet, GNOME Keyring), to save passwords.
- For H.264: OpenH264 2.5.1 or later at run time. Without it, the other codecs still work, at more bandwidth and CPU.

Build dependencies on Fedora:

```sh
sudo dnf install gcc clang-devel gtk4-devel libadwaita-devel alsa-lib-devel pipewire-devel
sudo dnf install openh264   # from Fedora's Cisco OpenH264 repository, enabled by default
```

## Build

```sh
cargo build --release
```

The binary is `target/release/remotini`.

## Usage

```
remotini [OPTIONS] [NAME | FILE.rdp | HOST[:PORT]]
remotini --list | --version | --help
```

| Argument | Effect |
| --- | --- |
| `NAME` | Opens the saved connection with this name (case-insensitive) for editing |
| `FILE.rdp` | Imports the `.rdp` file as a new, unsaved connection |
| `HOST[:PORT]` | Connects once to this host (default port 3389); nothing is saved |
| `--connect` | Connects immediately instead of showing the form |
| `--user NAME` | Username, as `DOMAIN\user`, `user@domain` or `.\user` (local account) |
| `--password PASSWORD` | Password for this connection, instead of the saved one or a prompt. Visible to other users in the process list |
| `--password-stdin` | Reads the password from standard input (one line, from a pipe) |
| `--login-screen` | Connects without credentials; sign in on the remote login screen |
| `--entra` | Signs in with Microsoft Entra ID, in the browser |
| `--monitors WHICH` | `single` (default: one window, one remote monitor), `all`, or connector names such as `DP-1,HDMI-A-1` |
| `--fullscreen`, `--windowed` | Opens the session windows full screen, each on its monitor, or as normal windows |
| `--share FOLDER` | Shares the folder with the remote computer, as a drive named after it. Can be given more than once |
| `--classic-graphics` | Uses classic bitmap updates instead of the graphics pipeline |
| `--udp`, `--no-udp` | Uses the reliable UDP transport when the server offers it (default), or connects over TCP only |
| `--list` | Prints the names of the saved connections |

Options given on the command line override the saved connection or `.rdp` file. Each launch is its own process, so several sessions can run side by side.

```sh
remotini --connect "Test VM"                                          # saved connection
remotini --connect work.rdp                                           # .rdp file
pass show vm | remotini --user alice --password-stdin --connect host  # scripted
```

### Shortcuts

| Keys | Effect |
| --- | --- |
| Ctrl+Alt+Enter | Toggle full screen on all session windows |
| Ctrl+Alt+Home | Minimize all session windows and return the keyboard to the local desktop |
| Ctrl+Alt+End | Send Ctrl+Alt+Del |

In full screen, rest the pointer at the top centre of the screen to show the window controls. The header bar's menu has **Send Keys** for common combinations.

### Keyboard layout

The remote computer is told the keyboard layout active when the session connects. Windows uses it on its login screen and adds it to a new session; a session that was already running keeps its layouts. Switching layouts during the session doesn't reach it. A layout Windows has no equivalent for (Colemak-DH or Neo, for example) leaves the choice to the remote computer. Some layouts, such as Colemak, exist only in Windows 11.

### Time zone

The remote computer is told this computer's time zone each time the session connects. Windows uses it for the session only if the **Allow time zone redirection** policy is on there (Computer Configuration > Administrative Templates > Windows Components > Remote Desktop Services > Remote Desktop Session Host > Device and Resource Redirection); it is off by default. A time zone changed during the session reaches it at the next connection.

### Connection settings

- **Sign in with** (General): Password, Remote login screen, or Microsoft Entra ID. Entra ID is for computers joined to Microsoft Entra ID that allow Entra sign-in for Remote Desktop. The host must be the computer's name, not its IP address, and the username (`user@domain`), if given, picks the account. When connecting, Remotini opens the sign-in page in the browser. When the browser asks whether to open the link with Remotini, allow it. Remotini registers itself for these links (`remotini-entra.desktop` in `~/.local/share/applications`). If the browser doesn't offer Remotini, copy the `ms-appx-web://…` address from the browser's developer tools (Network) into Remotini's dialog. The sign-in lasts for the session, reconnects included. With **Stay signed in**, a saved connection keeps it in the system keyring, and later connections skip the browser until Microsoft asks for a new sign-in.
- **Send system shortcuts** (Advanced): when Super, Alt+Tab and similar keys go to the remote computer: in full screen only (default), always, or never. The keyboard button in the header bar switches it during a session.
- **Prevent screen lock** (Advanced): keeps the remote computer from locking or showing you as away.
- **UDP transport** (Advanced): uses the reliable UDP transport when the server offers it, moving dynamic channels (such as the graphics pipeline) onto it; if it cannot come up or fails, the session continues over TCP. On by default.
- **Microphone** and **Camera** (Advanced): offer a local device to the remote computer. Both start off in every session; the header bar's device buttons turn them on and pick the device. When a remote app asks for a device that is off, a notification offers to turn it on. While off, the remote computer gets silence or black frames. With "System default", a camera a remote app is using stays until the app stops using it, even if the default changes; the microphone follows the default at once. If a device is unplugged or stops working, its button says why, the remote computer gets silence or black frames, and the device is opened again once it is back. While the camera is on, remote apps can change its settings (brightness, contrast, exposure, focus, white balance, pan, tilt, zoom, whichever the camera has). Changes apply to the local camera and stay after the session ends.
- **Shared folders** (Advanced): local folders the remote computer sees as drives: `\\tsclient\NAME`, and "NAME on COMPUTER" in File Explorer. The remote computer can read, change and delete anything in them; symbolic links are not followed. A folder that isn't there when the session connects isn't shared, and a notification says so. A copy in progress fails if the connection drops.
- **Monitors** (Display): a single monitor, all of them, or chosen ones, saved by connector name. Chosen monitors that aren't connected are skipped.
- **Visual effects** (Display): Automatic lets Windows choose for the network; Full, Balanced, Minimal and Custom set them.

Saved connections are TOML files in `~/.config/remotini/connections/`, and accepted certificates are in `~/.config/remotini/known_hosts.toml`. Passwords are never written to files or exported; with "Remember password" they go to the system keyring, as do Entra ID sign-ins when "Stay signed in" enabled.

### .rdp files

Import from the connections page's menu or with `remotini FILE.rdp`; export from a connection's ⋮ menu. A banner lists imported settings Remotini doesn't carry over (RD Gateway, RemoteApp, Windows drives, printers, smart cards and similar). Windows monitor numbers (`selectedmonitors`) don't carry over to Linux exactly: Remotini numbers local monitors primary first.

## Environment variables

| Variable | Effect |
| --- | --- |
| `REMOTINI_LOG` | Log filter, in [tracing filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) syntax (default `info`). Logs go to standard error |
| `REMOTINI_FRAME_BUFFERS` | Frame memory: `auto` (default), `udmabuf`, `gbm` or `memory`. Use `memory` if a graphics driver shows a broken picture |

```sh
REMOTINI_LOG=info,remotini=debug remotini --connect HOST 2>&1 | tee remotini.log
```

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
