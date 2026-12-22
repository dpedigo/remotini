# Working on the code

User-facing docs are in [README.md](README.md). Module docs (`//!`) explain how each part works; read them before changing a module.

## Checks

```sh
cargo clippy --all-targets   # must be warning-free
cargo test
```

Unit tests sit in each module. Tests that need a real PipeWire daemon and webcam are `#[ignore]`d (`capture/live_tests.rs`). Lints in `Cargo.toml` require a `// SAFETY:` comment on every `unsafe` block.

## Architecture

```
cli.rs ─► ui/connect (form, sign-in) ─► profiles::Profile::connect_params ─► ConnectParams
                                                                              │
ui/remote/controller.rs ◄── SessionEvent (async_channel) ── session thread ◄──┘ session::start
        │                                                      │
        └── SessionCommand (SessionHandle::send) ─────────────►│
        └── takes frames from SharedFrame ◄─── writes pixels ──┘
```

- **Engine and UI are split.** `session/`, `profiles/`, `capture/`, `cli.rs`, `storage.rs` and `sync.rs` don't use GTK. The contract between engine and UI is `session/mod.rs`: `ConnectParams` in, `SessionCommand` in, `SessionEvent` out.
- **Each session runs on its own thread** with a single-threaded tokio runtime. `session/mod.rs` loops connect → connected → reconnect; `session/connected/` is the `select!` loop of a live connection, with input, Suppress Output, resizing, reactivation, capture and the UDP tunnel in their own files. The UI runs on the GTK main loop and receives events with `glib::spawn_future_local`.
- **Pixels go through `SharedFrame`** (`session/graphics/framebuffer.rs`), never through messages. The session copies damage from the decoded image straight into the buffer the UI takes next and sends `FrameReady`; the controller takes the frame on the next frame-clock tick of a session window, without copying, so one texture is built per displayed frame.
- **Other threads reach the session loop through queues:** PipeWire callbacks (microphone, camera) through `session/devices/uplink.rs`, the clipboard through its own unbounded queue (`session/clipboard/mod.rs`; the command channel drops commands while connecting). The session loop never blocks on a device; opening and closing streams runs on worker threads (`session/devices/mod.rs`). Shared folders do their file I/O on one worker thread per folder and wake the loop to send the answers (`session/drives.rs`).
- **One PipeWire thread serves the whole app** (`capture/thread.rs`, through `Capture::shared()`, which never blocks).
- **State that outlives a connection** (clipboard bridge, audio backend, `SharedFrame`, layout, visibility, microphone and camera wishes, accepted certificate, Entra token) is carried across reconnects in `session/reconnect.rs`. New per-session state usually belongs there too.
- **Engine types have no serde derives.** `profiles/file.rs` maps the TOML format to `Profile`, and `profiles/rdpfile.rs` maps `.rdp` files.

## Performance

Low CPU and latency are a feature. Changes on the frame path keep to these rules:

- **No full-frame copy per update.** Only damaged rectangles are copied into pooled buffers (`session/graphics/framebuffer.rs`).
- **Never read frame buffers back on the CPU.** Pool buffers are dmabufs where possible (`session/graphics/frame_memory.rs`), and reading GPU-visible memory is very slow.
- **At most one texture per displayed frame.** Textures are built on a window's frame-clock tick, never directly on `FrameReady`.
- **Nothing blocks the session loop or the GTK main loop.** Device work runs on worker threads, and keyring calls are awaited.
- **Measure before and after.** The `graphics traffic` and `frame presentation` log lines report throughput and frame timing (`REMOTINI_STATS_INTERVAL`), and `REMOTINI_FRAME_BUFFERS=memory` compares against heap buffers.

## Where to change things

| Task | Files |
| --- | --- |
| New connection setting | `Profile` (`profiles/mod.rs`), `profiles/file.rs`, `profiles/connect.rs` → `ConnectParams`, the form (`ui/connect/form.rs`: build the row, fill it in `fill_rows`, read it in `read_profile`), `.rdp` mapping if any (`profiles/rdpfile.rs`) |
| New command-line option | `cli.rs`: parsing, `USAGE`, and `LaunchOptions`, or `Overrides::apply` for one that changes a connection setting; README |
| New UI → session request | `SessionCommand` (`session/mod.rs`), handled in `session/connected/mod.rs`; decide whether it survives a reconnect |
| New session → UI notice | `SessionEvent` (`session/mod.rs`), handled in `ui/remote/controller.rs` |
| Connector config, channels, TLS, NLA | `session/connect/`: the sequence and channels in `mod.rs`, what the client announces in `config.rs`, failure messages in `errors.rs` |
| UDP transport (MS-RDPEUDP, multitransport) | `session/udp.rs` (request decisions, bootstrap, tunnel state); the bootstrap during connection in `session/connect/mod.rs`, requests and the tunnel of a live connection in `session/connected/udp.rs`; certificate check in `session/connect/trust.rs`; UDP turned off for the session after a failure through `Carryover::udp_unavailable` (`session/reconnect.rs`) |
| Certificate trust | `session/connect/trust.rs`, `ui/remote/dialogs.rs` |
| Microsoft Entra ID sign-in | `session/entra.rs` (token, assertion), `session/entra/redirect.rs` (handler registration, the browser's hand-over; `--entra-redirect` in `cli.rs`), the exchange in `session/connect/mod.rs`, the dialog in `ui/remote/dialogs.rs`, the kept sign-in in `ui/connect/signin.rs` |
| Reconnect policy, error classification | `session/reconnect.rs` |
| Graphics pipeline client and failures | `session/graphics/pipeline.rs`, `session/graphics/fallback.rs`; tile reuse across reconnects in `session/graphics/tile_cache.rs`; Progressive tiles on several threads in `session/graphics/tile_threads.rs` |
| Frame buffers (heap, udmabuf, GBM) | `session/graphics/frame_memory.rs`; texture building in `ui/remote/texture.rs` |
| Resize and monitor layout | `session/resize.rs` (when to ask), `session/connected/resize.rs` (sending it), `session/layout.rs`; which windows go on which monitors in `ui/remote/plan.rs`, `geometry.rs` |
| Clipboard | `session/clipboard/`: `mod.rs` (bridge, watcher, queue, session-side handling, echo suppression), `backend.rs` (per-connection CLIPRDR backend, offers and locks, remote file lists), `files.rs` (local files: `text/uri-list`, file list, reads), `remote.rs` (remote files: tree, chunk cache), `remote_fs.rs` (FUSE mount) |
| Shared folders | `session/drives.rs`; the form's group in `ui/connect/folders.rs` |
| Microphone, camera | `session/devices/`: `microphone.rs`, `camera.rs`, `camera/properties.rs` (camera settings), `links.rs` (one connection's channels); `capture/` (`controls.rs`: camera controls); UI in `ui/remote/capture.rs`, `ui/devices.rs` |
| Keyboard, mouse, shortcuts | `ui/remote/input.rs`, `keymap.rs` (evdev → RDP scancodes) |
| Keyboard layout named to the server | `session/connect/keyboard/`: `rules.rs` (XKB rules), `layouts.rs` (XKB to Windows layout table); `ui/keyboard.rs` (the active layout from GDK) |
| Time zone named to the server | `session/connect/timezone/`: `mod.rs` (rules from libc's UTC offsets), `zones.rs` (Windows to IANA names) |
| Session window chrome | `ui/remote/window.rs`, `header.rs`, `reconnect.rs` (overlay), `dialogs.rs` |
| Connect window | `ui/connect/`: `list.rs`, `form.rs`, `folders.rs` (shared folders), `signin.rs` (password prompt, keyring), `import_export.rs` |
| Keyring | `profiles/secrets.rs` (`oo7`) |
| Styles, shared widget builders | `ui/style.css`, `ui/widgets.rs` |

## Rules

- **Keep the `io::Error` in the error chain** at every network failure. Reconnect retries only errors with a transient-kind `io::Error` in the `anyhow` chain. Use `reconnect::net_error` or `.context()`, never `anyhow!("...")`. A connection that closes during sign-in is deliberately not transient: retrying a rejected password can lock the account.
- **Write every `ResponseFrame` from `ActiveStage`, in order.** They carry acknowledgements; dropping one stalls graphics.
- **IronRDP rectangles are inclusive:** width is `right - left + 1`.
- **Publish the exact rectangles from `ActiveStage::take_damage_regions`.** A `GraphicsUpdate` only carries their union.
- **Set `support_dyn_vc_gfx_protocol` only when the `GraphicsPipelineClient` channel is registered,** or the desktop stays blank.
- **Audio and microphone need an `Rdpdr` channel** attached; Windows opens audio channels only if the client offers device redirection. `drives::channel` builds it: it serves the shared folders, or announces no devices when there are none.
- **During reactivation, only I/O-channel PDUs go to the activation sequence;** everything else goes to `ActiveStage::process`. Input that arrives meanwhile is held and sent afterwards.
- **The trust decision happens after TLS and before CredSSP, the Entra assertion or Client Info.** `ironrdp_tls::upgrade` accepts any certificate, so no credentials may be sent before `session/connect/trust.rs` decides.
- **The clipboard bridge and audio backend are created once per session,** and `Clipboard::channel()` and `SharedPlayback::static_channel()` are called for each new connector.
- **Display Control often opens only after logon.** Resize requests wait for it (`session/resize.rs`).
- **Session header buttons must not take focus on click,** or keys stop reaching the remote computer. Pack them with `header::pack_button`.
- **Accessibility:** `AdwActionRow`, `AdwButtonRow` and `GtkCheckButton` have no AT-SPI action. Give a row a real `GtkButton` as its activatable widget (`widgets::activatable_row`), and use `AdwSwitchRow` instead of a check button.
- **KWin stops ticking windows it doesn't draw** (minimized, other desktop, locked screen). The controller relies on that to detect hidden windows and pause graphics (`SetVisible`), and to restore all minimized windows together (`Controller::follow_suspended`).
