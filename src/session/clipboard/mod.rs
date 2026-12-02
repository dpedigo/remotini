//! Clipboard redirection (CLIPRDR) between the RDP server and the local Wayland/X11 clipboard.
//!
//! # The bridge
//!
//! The OS side is `ironrdp-cliprdr-native`'s `LinuxClipboard`, which handles text and images on its own
//! thread and reports what it wants to send through a [`ClipboardMessageProxy`]. The proxy feeds a dedicated
//! queue rather than the session command channel, which drops commands while connecting: losing a clipboard
//! message would break a clipboard transaction. The queue carries [`Outgoing`] items.
//!
//! # Files (Linux to Windows)
//!
//! The bridge never offers files. Files copied in a file manager appear on the Wayland clipboard as
//! `text/uri-list` with `file://` URIs, and `files.rs` walks them into a list the remote can paste in File
//! Explorer.
//!
//! - **Watcher.** `open` makes a second data-control connection, "B"; the bridge's own is "A". The watcher
//!   reads the selection and sets it for the remote's files (below). Without data-control (GNOME, X11) no
//!   files are offered or advertised in either direction and text and images work as before.
//! - **Interception.** The bridge announces its clipboard with `SendInitiateCopy` on every local change.
//!   [`QueueProxy`] turns that into [`Outgoing::Announce`], adding the files found by [`Probe::probe`]: the
//!   watcher's current selection, cached per selection serial. A cached file list is read again for each
//!   announcement, since the watcher may not have seen the change yet. Only `file://` URIs of this
//!   computer count; any other URI (links) means no files.
//! - **Correction.** The two Wayland connections learn of a copy independently, so the watcher can lag behind
//!   the bridge's announcement. Its change callback wakes the "clipboard-watch" thread, which probes again and,
//!   when there are files, announces them together with the text and image formats of the selection. When
//!   the serial is already cached this does nothing.
//! - **Session thread.** [`process_message`] sends an announcement as a file copy when the remote negotiated
//!   `STREAM_FILECLIP_ENABLED` (without huge file support, files over 4 GiB are left out), otherwise as a
//!   plain copy. [`FilesBackend`] wraps the bridge's backend for each connection: it advertises the file
//!   capabilities, keeps the files of the latest Format List sent and a snapshot of them for each lock (the
//!   same lists `Cliprdr` validates requests against), and passes the remote's `FileContentsRequest`s to the
//!   reader.
//! - **Reader.** The "clipboard-files" thread does the disk I/O for those requests and queues the answers as
//!   [`Outgoing::FileContents`], tagged with the connection id so that an answer that arrives after a
//!   reconnect is dropped.
//!
//! # Files (Windows to Linux)
//!
//! Files copied in File Explorer are shown to local programs as a read-only FUSE file system, and read from the
//! remote when a program reads them. `remote.rs` holds the tree and the cache (see there), `remote_fs.rs` the
//! mount.
//!
//! 1. **Format List.** `FilesBackend::on_remote_copy` hands the Format List to the bridge. When it holds a
//!    format named `FileGroupDescriptorW` and `STREAM_FILECLIP_ENABLED` was negotiated, it queues
//!    [`Outgoing::FetchFileList`]. The session thread (not the callback, which runs inside `ActiveStage`)
//!    calls `Cliprdr::initiate_paste` when the connection is current and the channel ready. `Cliprdr` answers
//!    Format Data Requests in order, and [`FilesBackend`] keeps the same queue of who asked, so a failed or
//!    unreadable file list never reaches the bridge as the answer to its own paste. `Cliprdr` locks
//!    the remote's clipboard on its own when the list arrives, which keeps the files readable while
//!    the remote's clipboard changes.
//! 2. **File list.** `on_remote_file_list` publishes a generation into [`RemoteFiles`] and hands it to the
//!    clipboard-watch thread.
//! 3. **Mount.** That thread mounts the file system at `$XDG_RUNTIME_DIR/remotini/clipboard-<pid>` when the
//!    first list arrives and sets the watcher's selection to `text/uri-list` and
//!    `x-special/gnome-copied-files` (a copy), with the URI of each top-level item of the generation. If
//!    mounting fails (no `fusermount3` or `/dev/fuse`), a warning is logged once and no remote files are
//!    offered. The mount goes when [`Clipboard`] is dropped, after every pending read has failed.
//! 4. **Reads.** A program reading a file makes [`RemoteFiles`] queue [`Outgoing::RequestFileContents`]; the
//!    session thread sends it, or fails the read when the connection is gone or the channel not ready.
//!    The answer reaches the cache through `FilesBackend::on_file_contents_response`, the one place a stream
//!    ends.
//!
//! Text the remote copied together with the files is not offered once the file list is published: the
//! file selection replaces it. A cut on the remote is treated as a copy.
//!
//! # Echo suppression
//!
//! Setting the watcher's selection makes the bridge see a foreign copy and announce an empty local
//! clipboard. Sending that Format List would replace the remote's clipboard and drop the lock the reads depend
//! on. [`QueueProxy`] therefore marks an announcement taken while the watcher owns the selection
//! (`Outgoing::Announce::own`), the probe does not read a selection it owns, and the correction path does
//! nothing then. The session thread drops such an announcement when the channel is ready. When it is not (the
//! channel initializes after a reconnect and only becomes ready after the first Format List's response), it
//! sends an empty Format List instead, so that initialization completes.
//!
//! A copy made locally within milliseconds of the watcher setting the selection may be taken for that echo
//! and not reach the remote.

mod backend;
mod files;
mod remote;
mod remote_fs;

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse,
};
use ironrdp::cliprdr::{Cliprdr, CliprdrClient};
use ironrdp::session::ActiveStage;
use ironrdp_cliprdr_native::LinuxClipboard;
use ironrdp_cliprdr_native::data_control::{
    Content, DataControl, Error as DataControlError, find_mime_match,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use self::backend::{FileLink, FilesBackend, Paste};
use self::files::LocalFileSource;
use self::remote::{Published, RemoteFiles};
use self::remote_fs::Mount;
use crate::sync::LockExt as _;

const URI_LIST: &str = "text/uri-list";
const TEXT: &str = "text/plain;charset=utf-8";
const PNG: &str = "image/png";
/// What GNOME and KDE file managers read to tell a copy from a cut.
const COPIED_FILES: &str = "x-special/gnome-copied-files";

/// Reads of the watcher's selection that may fail with a changed selection before giving up.
const PROBE_ATTEMPTS: usize = 3;

/// What the clipboard threads hand to the session loop.
#[derive(Debug)]
pub(super) enum Outgoing {
    /// Any other message of the bridge.
    Message(ClipboardMessage),
    /// The local clipboard changed: advertise `formats`, or `files` if there are any.
    ///
    /// `own` marks an announcement of a selection this process set itself (the remote's files): it is not a
    /// copy by the user and must not reach the remote.
    Announce {
        formats: Vec<ClipboardFormat>,
        files: Option<Arc<LocalFileSource>>,
        own: bool,
    },
    /// The contents the remote asked for, read by the reader thread for the connection `connection`.
    FileContents {
        connection: u64,
        response: FileContentsResponse<'static>,
    },
    /// The remote copied files: fetch the file list in `format` from it.
    FetchFileList {
        connection: u64,
        format: ClipboardFormatId,
    },
    /// Read a range of a remote file, for a read of the mount.
    RequestFileContents {
        connection: u64,
        request: FileContentsRequest,
    },
}

/// Work for the clipboard-watch thread.
#[derive(Debug)]
enum WatchMessage {
    /// The watcher saw the selection change, or it is time to stop.
    Changed,
    /// The remote copied files: offer them on the local clipboard.
    Publish(Published),
}

/// Work for the reader thread.
#[derive(Debug)]
enum ReaderMessage {
    Read {
        connection: u64,
        source: Arc<LocalFileSource>,
        request: FileContentsRequest,
    },
    Stop,
}

/// Hands the clipboard thread's messages to the session loop, finding the files of a copy on the way.
#[derive(Debug)]
struct QueueProxy {
    queue: UnboundedSender<Outgoing>,
    probe: Option<Arc<Probe>>,
}

impl ClipboardMessageProxy for QueueProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let own = self
            .probe
            .as_ref()
            .is_some_and(|probe| probe.owns_selection());
        let outgoing = outgoing(message, own, || {
            self.probe
                .as_ref()
                .and_then(|probe| probe.probe(Reuse::OnlyWithoutFiles))
        });
        // Fails only once the session is gone, when nobody is interested any more.
        let _ = self.queue.send(outgoing);
    }
}

/// The queue item for a message of the bridge. `own` tells that the watcher holds the selection; then nothing
/// is probed, since the selection is not the user's.
fn outgoing(
    message: ClipboardMessage,
    own: bool,
    files: impl FnOnce() -> Option<Arc<LocalFileSource>>,
) -> Outgoing {
    match message {
        ClipboardMessage::SendInitiateCopy(formats) => Outgoing::Announce {
            formats,
            files: if own { None } else { files() },
            own,
        },
        other => Outgoing::Message(other),
    }
}

/// What to do with an announcement of the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Announcement {
    /// Advertise it to the remote.
    Send,
    /// Do nothing: it only echoes the selection set for the remote's files, and a Format List would replace
    /// the remote's clipboard and drop the lock the reads of those files depend on.
    Ignore,
    /// Send an empty Format List: the channel is initializing (after a reconnect) and needs the bridge's
    /// first Format List to finish.
    Initialize,
}

fn classify_announcement(own: bool, ready: bool) -> Announcement {
    match (own, ready) {
        (false, _) => Announcement::Send,
        (true, true) => Announcement::Ignore,
        (true, false) => Announcement::Initialize,
    }
}

/// Finds the files on the clipboard through the watcher's data-control connection, which also offers the
/// remote's files.
struct Probe {
    watcher: DataControl,
    /// The clipboard as last examined. Held during a probe, so that the bridge thread and the watch thread
    /// do not read the same selection twice.
    last: Mutex<Option<Examined>>,
    stop: AtomicBool,
}

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Probe").finish_non_exhaustive()
    }
}

/// What a probe found.
struct Examined {
    /// The watcher's serial at the read.
    serial: u32,
    /// The `text/uri-list` read, if any: reading the same list at the same serial needs no new walk.
    uri_list: Option<Vec<u8>>,
    files: Option<Arc<LocalFileSource>>,
}

/// When [`Probe::probe`] may answer from its cache instead of reading the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reuse {
    /// Whenever the watcher's serial is unchanged.
    Always,
    /// Only when the cached answer is "no files". The bridge announces a change the watcher may not have
    /// seen yet, so an unchanged serial doesn't prove that the files are still there. A fresh read needs a
    /// round trip to the compositor, which delivers the change to the watcher if it is pending.
    OnlyWithoutFiles,
}

impl Probe {
    /// The files on the clipboard now, if it holds only local files. Blocks while the source of the
    /// selection delivers its URI list (at most five seconds per read).
    fn probe(&self, reuse: Reuse) -> Option<Arc<LocalFileSource>> {
        if self.owns_selection() {
            return None;
        }
        let mut last = self.last.locked();
        let serial = self.watcher.serial();
        if let Some(cached) = last.as_ref()
            && cached.serial == serial
            && (reuse == Reuse::Always || cached.files.is_none())
        {
            return cached.files.clone();
        }
        let (serial, uri_list) = self.detect()?;
        // The other thread may have walked this very copy: same serial, same list.
        let files = match last.take() {
            Some(cached)
                if cached.serial == serial && uri_list.is_some() && cached.uri_list == uri_list =>
            {
                cached.files
            }
            _ => uri_list.as_deref().and_then(local_files),
        };
        *last = Some(Examined {
            serial,
            uri_list,
            files: files.clone(),
        });
        files
    }

    /// Whether the watcher set the selection itself: the remote's files, not something to read.
    fn owns_selection(&self) -> bool {
        self.watcher.owns_selection()
    }

    /// Whether the clipboard was already examined in its current state.
    fn is_cached(&self) -> bool {
        let last = self.last.locked();
        last.as_ref()
            .is_some_and(|cached| cached.serial == self.watcher.serial())
    }

    /// Reads the selection's `text/uri-list`, with the serial it was read at; `None` when stopped.
    fn detect(&self) -> Option<(u32, Option<Vec<u8>>)> {
        let mut serial = self.watcher.serial();
        for _ in 0..PROBE_ATTEMPTS {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            serial = self.watcher.serial();
            if find_mime_match(URI_LIST, &self.watcher.selection_mime_types()).is_none() {
                return Some((serial, None));
            }
            match self.watcher.read(URI_LIST) {
                Ok(data) => return Some((serial, data)),
                Err(DataControlError::SelectionChanged) => {}
                Err(error) => {
                    tracing::debug!(%error, "cannot read the clipboard's file list");
                    return Some((serial, None));
                }
            }
        }
        // Still changing; the next probe sees another serial and tries again.
        Some((serial, None))
    }

    /// The formats the bridge advertises for a selection that offers these MIME types.
    fn formats(&self) -> Vec<ClipboardFormat> {
        let mimes = self.watcher.selection_mime_types();
        let mut formats = Vec::new();
        if find_mime_match(TEXT, &mimes).is_some() {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
        }
        if find_mime_match(PNG, &mimes).is_some() {
            formats.extend([
                ClipboardFormat::new(ClipboardFormatId::CF_DIB),
                ClipboardFormat::new(ClipboardFormatId::CF_DIBV5),
            ]);
        }
        formats
    }
}

/// The file list for the contents of a `text/uri-list`; `None` unless they are local files.
fn local_files(uri_list: &[u8]) -> Option<Arc<LocalFileSource>> {
    let roots = files::parse_uri_list(uri_list)?;
    let source = LocalFileSource::build(&roots);
    (!source.is_empty()).then(|| Arc::new(source))
}

/// The threads and handles that exist only with a watcher.
struct FileSupport {
    probe: Arc<Probe>,
    remote: Arc<RemoteFiles>,
    reader: Sender<ReaderMessage>,
    watch: Sender<WatchMessage>,
    threads: Vec<JoinHandle<()>>,
}

impl FileSupport {
    /// Connects the watcher and starts the threads; `None` without data-control.
    fn start(queue: &UnboundedSender<Outgoing>) -> Option<Self> {
        let watcher = match DataControl::connect() {
            Ok(watcher) => watcher,
            Err(error) => {
                tracing::info!(%error, "no data-control clipboard; files cannot be copied to the remote computer");
                return None;
            }
        };
        let (watch, messages) = channel();
        let callback_watch = watch.clone();
        watcher.on_change(move |_| {
            // The watch thread does the work; this runs on the watcher's thread and must not block.
            let _ = callback_watch.send(WatchMessage::Changed);
        });
        let remote = Arc::new(RemoteFiles::new(queue.clone()));
        let probe = Arc::new(Probe {
            watcher,
            last: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let (reader, jobs) = channel();
        let threads = [
            spawn("clipboard-watch", {
                let (probe, remote, queue) =
                    (Arc::clone(&probe), Arc::clone(&remote), queue.clone());
                move || run_watch(&probe, &remote, &messages, &queue)
            }),
            spawn("clipboard-files", {
                let queue = queue.clone();
                move || read_files(&jobs, &queue)
            }),
        ]
        .into_iter()
        .collect::<Option<Vec<_>>>();
        let Some(threads) = threads else {
            probe.stop.store(true, Ordering::Relaxed);
            return None;
        };
        Some(Self {
            probe,
            remote,
            reader,
            watch,
            threads,
        })
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .inspect_err(|error| tracing::warn!(%error, name, "cannot start a clipboard thread"))
        .ok()
}

/// Re-announces files the bridge's announcement may have missed, each time the watcher sees a change, and
/// offers the remote's files on the local clipboard. It owns the mount of those files, which it makes when the
/// first file list arrives and removes on return.
fn run_watch(
    probe: &Probe,
    remote: &Arc<RemoteFiles>,
    messages: &Receiver<WatchMessage>,
    queue: &UnboundedSender<Outgoing>,
) {
    let mut mount = RemoteMount::NotTried;
    while let Ok(message) = messages.recv() {
        if probe.stop.load(Ordering::Relaxed) {
            return;
        }
        match message {
            WatchMessage::Publish(published) => {
                offer_remote_files(probe, remote, &mut mount, &published);
            }
            WatchMessage::Changed => correct_announcement(probe, queue),
        }
    }
}

/// Announces the files of a copy the bridge's announcement missed.
fn correct_announcement(probe: &Probe, queue: &UnboundedSender<Outgoing>) {
    if probe.is_cached() {
        return;
    }
    let Some(files) = probe.probe(Reuse::Always) else {
        return;
    };
    let _ = queue.send(Outgoing::Announce {
        formats: probe.formats(),
        files: Some(files),
        own: false,
    });
}

/// The mount of the remote's files, made once.
enum RemoteMount {
    NotTried,
    Mounted(Mount),
    /// Mounting failed; no remote files are offered.
    Failed,
}

/// Makes the selection the files of `published`, mounting the file system first if needed.
fn offer_remote_files(
    probe: &Probe,
    remote: &Arc<RemoteFiles>,
    mount: &mut RemoteMount,
    published: &Published,
) {
    if matches!(mount, RemoteMount::NotTried) {
        *mount = match Mount::create(Arc::clone(remote)) {
            Ok(mounted) => RemoteMount::Mounted(mounted),
            Err(error) => {
                tracing::warn!(%error, "cannot mount the remote's files; they cannot be pasted here");
                RemoteMount::Failed
            }
        };
    }
    let RemoteMount::Mounted(mounted) = mount else {
        return;
    };
    let uris = file_uris(mounted.path(), published);
    if uris.is_empty() {
        return;
    }
    let content = Content::new()
        .data(URI_LIST, uri_list(&uris))
        .data(COPIED_FILES, copied_files(&uris));
    if let Err(error) = probe.watcher.set_selection(content) {
        tracing::debug!(%error, "cannot offer the remote's files");
    }
}

/// The `file://` URIs of the items of a generation under `mount`.
fn file_uris(mount: &Path, published: &Published) -> Vec<String> {
    let directory = mount.join(published.number.to_string());
    published
        .items
        .iter()
        .map(|item| file_uri(&directory.join(item)))
        .collect()
}

/// The `text/uri-list` for `uris`: one per line, CRLF-terminated.
fn uri_list(uris: &[String]) -> String {
    uris.iter().map(|uri| format!("{uri}\r\n")).collect()
}

/// The `x-special/gnome-copied-files` content: the action, then the URIs, one per line.
fn copied_files(uris: &[String]) -> String {
    format!("copy\n{}", uris.join("\n"))
}

/// The `file://` URI of an absolute path, with every byte outside unreserved characters and `/` encoded.
fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// Answers the remote's file contents requests from the disk.
fn read_files(jobs: &Receiver<ReaderMessage>, queue: &UnboundedSender<Outgoing>) {
    while let Ok(ReaderMessage::Read {
        connection,
        source,
        request,
    }) = jobs.recv()
    {
        let response = source.file_contents(&request);
        if queue
            .send(Outgoing::FileContents {
                connection,
                response,
            })
            .is_err()
        {
            return;
        }
    }
}

/// The OS clipboard bridge. Keep it alive for the whole session and drop it on the session thread:
/// dropping joins the clipboard threads.
pub(super) struct Clipboard {
    bridge: LinuxClipboard,
    files: Option<FileSupport>,
    queue: UnboundedSender<Outgoing>,
    connections: AtomicU64,
}

/// Messages from the OS clipboard waiting to be sent to the server.
pub(super) struct ClipboardQueue(UnboundedReceiver<Outgoing>);

impl Clipboard {
    /// Opens the OS clipboard. Blocks for up to 10 s, so never call this on the UI thread.
    ///
    /// Returns `None` (after a warning) if it cannot be opened; the session then runs without clipboard.
    pub(super) fn open() -> Option<(Self, ClipboardQueue)> {
        let (tx, rx) = unbounded_channel();
        let files = FileSupport::start(&tx);
        let proxy = QueueProxy {
            queue: tx.clone(),
            probe: files.as_ref().map(|files| Arc::clone(&files.probe)),
        };
        match LinuxClipboard::new(proxy) {
            Ok(bridge) => Some((
                Self {
                    bridge,
                    files,
                    queue: tx,
                    connections: AtomicU64::new(0),
                },
                ClipboardQueue(rx),
            )),
            Err(error) => {
                tracing::warn!(%error, "clipboard unavailable; continuing without it");
                None
            }
        }
    }

    /// A fresh CLIPRDR static channel processor backed by this bridge.
    pub(super) fn channel(&self) -> CliprdrClient {
        let connection = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(files) = &self.files {
            files.remote.connection_started(connection);
        }
        Cliprdr::new(Box::new(FilesBackend::new(
            self.bridge.backend_factory().build_cliprdr_backend(),
            connection,
            self.files.as_ref().map(|files| FileLink {
                reader: files.reader.clone(),
                remote: Arc::clone(&files.remote),
                watch: files.watch.clone(),
            }),
            self.queue.clone(),
        )))
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let Some(files) = self.files.take() else {
            return;
        };
        // Reads of the mount must not wait for answers that will not come.
        files.remote.shutdown();
        files.probe.stop.store(true, Ordering::Relaxed);
        let _ = files.watch.send(WatchMessage::Changed);
        let _ = files.reader.send(ReaderMessage::Stop);
        for thread in files.threads {
            let _ = thread.join();
        }
    }
}

impl ClipboardQueue {
    /// The next item from the OS clipboard; `None` once the bridge is gone.
    pub(super) async fn recv(&mut self) -> Option<Outgoing> {
        self.0.recv().await
    }

    /// Drops what is queued now. Used before a reconnect: those items answer the old connection's
    /// clipboard exchanges and would confuse the new one.
    pub(super) fn discard_pending(&mut self) {
        while self.0.try_recv().is_ok() {}
    }
}

/// Applies one queued item to the CLIPRDR channel and returns the bytes to send, if any.
///
/// Clipboard problems never end the session: errors are logged and the item is dropped.
pub(super) fn process_message(stage: &mut ActiveStage, item: Outgoing) -> Vec<u8> {
    if stage.get_svc_processor::<CliprdrClient>().is_none() {
        tracing::debug!("clipboard message dropped: no clipboard channel");
        return Vec::new();
    }
    match item {
        Outgoing::Message(message) => process_bridge_message(stage, message),
        Outgoing::Announce {
            formats,
            files,
            own,
        } => announce(stage, &formats, files, own),
        Outgoing::FetchFileList { connection, format } => {
            fetch_file_list(stage, connection, format)
        }
        Outgoing::RequestFileContents {
            connection,
            request,
        } => request_file_contents(stage, connection, request),
        Outgoing::FileContents {
            connection,
            response,
        } => submit_file_contents(stage, connection, response),
    }
}

/// Whether the channel belongs to `connection` and is ready for its exchanges.
fn is_current(cliprdr: &CliprdrClient, connection: u64) -> bool {
    cliprdr
        .downcast_backend::<FilesBackend>()
        .is_some_and(|backend| backend.connection() == connection)
        && cliprdr.is_ready()
}

/// Sends the reader's answer to a request of the remote, if it is for this connection.
fn submit_file_contents(
    stage: &mut ActiveStage,
    connection: u64,
    response: FileContentsResponse<'static>,
) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    if !is_current(cliprdr, connection) {
        tracing::debug!("file contents dropped: the connection changed or is not ready");
        return Vec::new();
    }
    let messages = cliprdr.submit_file_contents(response);
    encode(stage, messages)
}

/// Advertises the local clipboard: as files when there are some and the remote accepts them, else as
/// `formats`. The files are recorded only when their Format List was sent, so the backend serves the same
/// list `Cliprdr` validates requests against.
fn announce(
    stage: &mut ActiveStage,
    formats: &[ClipboardFormat],
    files: Option<Arc<LocalFileSource>>,
    own: bool,
) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    match classify_announcement(own, cliprdr.is_ready()) {
        Announcement::Send => {}
        Announcement::Ignore => {
            tracing::debug!("announcement of the remote's own files dropped");
            return Vec::new();
        }
        Announcement::Initialize => return send_formats(stage, &[]),
    }
    let offer = files
        .filter(|_| cliprdr.is_ready())
        .and_then(|files| files_for(cliprdr.downcast_backend::<FilesBackend>()?, files));
    if let Some(source) = offer {
        let messages = cliprdr.initiate_file_copy(source.descriptors());
        if let Some(bytes) = try_encode(stage, messages) {
            record_offer(stage, Some(source));
            return bytes;
        }
    }
    send_formats(stage, formats)
}

/// Sends a plain Format List.
fn send_formats(stage: &mut ActiveStage, formats: &[ClipboardFormat]) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    let messages = cliprdr.initiate_copy(formats);
    let bytes = try_encode(stage, messages);
    if bytes.is_some() {
        record_offer(stage, None);
    }
    bytes.unwrap_or_default()
}

/// Asks the remote for the file list of its latest copy, if this connection is still the one that copied.
fn fetch_file_list(stage: &mut ActiveStage, connection: u64, format: ClipboardFormatId) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    if !is_current(cliprdr, connection) {
        tracing::debug!("file list request dropped: the connection changed or is not ready");
        return Vec::new();
    }
    let messages = initiate_paste(cliprdr, format, Paste::FileList);
    encode(stage, messages)
}

/// Sends a Format Data Request, telling the backend who made it so that it can route the response.
fn initiate_paste(
    cliprdr: &mut CliprdrClient,
    format: ClipboardFormatId,
    paste: Paste,
) -> ironrdp::pdu::PduResult<ironrdp::svc::SvcProcessorMessages<CliprdrClient>> {
    if let Some(backend) = cliprdr.downcast_backend_mut::<FilesBackend>() {
        backend.paste_starting(paste);
    }
    let messages = cliprdr.initiate_paste(format);
    if let Some(backend) = cliprdr.downcast_backend_mut::<FilesBackend>() {
        backend.paste_made(messages.is_ok());
    }
    messages
}

/// Sends a read of a remote file, or fails it when the connection it was meant for is gone.
fn request_file_contents(
    stage: &mut ActiveStage,
    connection: u64,
    request: FileContentsRequest,
) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    if !is_current(cliprdr, connection) {
        tracing::debug!("file contents request failed: the connection changed or is not ready");
        if let Some(remote) = cliprdr
            .downcast_backend::<FilesBackend>()
            .and_then(FilesBackend::remote)
        {
            remote.fail_stream(request.stream_id);
        }
        return Vec::new();
    }
    // A failure is reported through the backend, which fails the stream.
    let messages = cliprdr.request_file_contents(request);
    encode(stage, messages)
}

/// The files to offer to this connection's remote; `None` if it takes no files or none is left.
fn files_for(backend: &FilesBackend, files: Arc<LocalFileSource>) -> Option<Arc<LocalFileSource>> {
    let negotiated = backend.negotiated();
    if !negotiated.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED) {
        return None;
    }
    if negotiated.contains(ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED) {
        return Some(files);
    }
    let fitting = files.without_huge_files();
    (!fitting.is_empty()).then_some(fitting)
}

fn record_offer(stage: &mut ActiveStage, source: Option<Arc<LocalFileSource>>) {
    if let Some(backend) = stage
        .get_svc_processor_mut::<CliprdrClient>()
        .and_then(|cliprdr| cliprdr.downcast_backend_mut::<FilesBackend>())
    {
        backend.offer(source);
    }
}

/// Applies one of the bridge's own messages.
fn process_bridge_message(stage: &mut ActiveStage, message: ClipboardMessage) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    // These fail inside the channel (and would be an error) until initialization has finished.
    let needs_ready = matches!(
        message,
        ClipboardMessage::SendInitiateFileCopy(_)
            | ClipboardMessage::SendFormatData(_)
            | ClipboardMessage::SendInitiatePaste(_)
            | ClipboardMessage::SendFileContentsResponse(_)
    );
    if needs_ready && !cliprdr.is_ready() {
        tracing::debug!("clipboard message dropped: the channel is not ready");
        return Vec::new();
    }
    let messages = match message {
        // Announcements are intercepted and arrive as `Outgoing::Announce`.
        ClipboardMessage::SendInitiateCopy(formats) => cliprdr.initiate_copy(&formats),
        ClipboardMessage::SendInitiateFileCopy(files) => cliprdr.initiate_file_copy(files),
        ClipboardMessage::SendFormatData(response) => cliprdr.submit_format_data(response),
        ClipboardMessage::SendInitiatePaste(format) => {
            initiate_paste(cliprdr, format, Paste::Bridge)
        }
        ClipboardMessage::SendFileContentsRequest(request) => {
            cliprdr.request_file_contents(request)
        }
        ClipboardMessage::SendFileContentsResponse(response) => {
            cliprdr.submit_file_contents(response)
        }
        ClipboardMessage::Error(error) => {
            tracing::warn!(%error, "clipboard backend error");
            return Vec::new();
        }
    };
    encode(stage, messages)
}

/// Periodic housekeeping (expired locks and stale transfers); returns the bytes to send, if any.
pub(super) fn drive_timeouts(stage: &mut ActiveStage) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    let messages = cliprdr.drive_timeouts();
    encode(stage, messages)
}

fn encode<E: std::fmt::Display>(
    stage: &ActiveStage,
    messages: Result<ironrdp::svc::SvcProcessorMessages<CliprdrClient>, E>,
) -> Vec<u8> {
    try_encode(stage, messages).unwrap_or_default()
}

/// The bytes of the messages, or `None` (after a warning) if the operation or the encoding failed.
fn try_encode<E: std::fmt::Display>(
    stage: &ActiveStage,
    messages: Result<ironrdp::svc::SvcProcessorMessages<CliprdrClient>, E>,
) -> Option<Vec<u8>> {
    let messages = messages
        .inspect_err(|error| tracing::warn!(%error, "clipboard operation failed"))
        .ok()?;
    stage
        .process_svc_processor_messages(messages)
        .inspect_err(|error| tracing::warn!(%error, "could not encode a clipboard message"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(own: bool) -> (Outgoing, bool) {
        let mut probed = false;
        let item = outgoing(ClipboardMessage::SendInitiateCopy(Vec::new()), own, || {
            probed = true;
            None
        });
        (item, probed)
    }

    #[test]
    fn announcements_carry_whether_the_selection_is_ours() {
        let (item, probed) = announcement(false);
        assert!(probed);
        assert!(matches!(item, Outgoing::Announce { own: false, .. }));
        // The remote's own files are not probed for local ones.
        let (item, probed) = announcement(true);
        assert!(!probed);
        assert!(matches!(
            item,
            Outgoing::Announce {
                own: true,
                files: None,
                ..
            }
        ));
        assert!(matches!(
            outgoing(
                ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_TEXT),
                true,
                || None
            ),
            Outgoing::Message(_)
        ));
    }

    #[test]
    fn our_own_announcement_is_dropped_unless_the_channel_is_initializing() {
        assert_eq!(classify_announcement(false, true), Announcement::Send);
        assert_eq!(classify_announcement(false, false), Announcement::Send);
        assert_eq!(classify_announcement(true, true), Announcement::Ignore);
        assert_eq!(classify_announcement(true, false), Announcement::Initialize);
    }

    #[test]
    fn uris_encode_everything_but_unreserved_characters() {
        assert_eq!(
            file_uri(Path::new(
                "/run/user/1000/remotini/clipboard-7/3/a b#%é~_-.txt"
            )),
            "file:///run/user/1000/remotini/clipboard-7/3/a%20b%23%25%C3%A9~_-.txt"
        );
    }

    #[test]
    fn the_selection_lists_the_top_level_items() {
        let published = Published {
            number: 3,
            items: vec!["a b".to_owned(), "dir".to_owned()],
        };
        let uris = file_uris(Path::new("/run/m"), &published);
        assert_eq!(uris, ["file:///run/m/3/a%20b", "file:///run/m/3/dir"]);
        assert_eq!(
            uri_list(&uris),
            "file:///run/m/3/a%20b\r\nfile:///run/m/3/dir\r\n"
        );
        assert_eq!(
            copied_files(&uris),
            "copy\nfile:///run/m/3/a%20b\nfile:///run/m/3/dir"
        );
        // The URIs read back as the paths.
        let paths = files::parse_uri_list(uri_list(&uris).as_bytes()).unwrap();
        assert_eq!(paths[0], Path::new("/run/m/3/a b"));
    }
}
