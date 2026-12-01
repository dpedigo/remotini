//! Clipboard redirection (CLIPRDR) between the RDP server and the local Wayland/X11 clipboard.
//!
//! The OS side is `ironrdp-cliprdr-native`'s `LinuxClipboard`, which runs its own thread and reports what
//! it wants to send through a [`ClipboardMessageProxy`]. The proxy feeds a dedicated queue rather than the
//! session command channel, which drops commands while connecting: losing a clipboard message would
//! break a clipboard transaction.

use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};
use ironrdp::cliprdr::{Cliprdr, CliprdrClient};
use ironrdp::session::ActiveStage;
use ironrdp_cliprdr_native::LinuxClipboard;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Hands the clipboard thread's messages to the session loop.
#[derive(Debug)]
struct QueueProxy(UnboundedSender<ClipboardMessage>);

impl ClipboardMessageProxy for QueueProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        // Fails only once the session is gone, when nobody is interested any more.
        let _ = self.0.send(message);
    }
}

/// The OS clipboard bridge. Keep it alive for the whole session and drop it on the session thread:
/// dropping joins the clipboard thread.
pub(super) struct Clipboard {
    bridge: LinuxClipboard,
}

/// Messages from the OS clipboard waiting to be sent to the server.
pub(super) struct ClipboardQueue(UnboundedReceiver<ClipboardMessage>);

impl Clipboard {
    /// Opens the OS clipboard. Blocks for up to 10 s, so never call this on the UI thread.
    ///
    /// Returns `None` (after a warning) if it cannot be opened; the session then runs without clipboard.
    pub(super) fn open() -> Option<(Self, ClipboardQueue)> {
        let (tx, rx) = unbounded_channel();
        match LinuxClipboard::new(QueueProxy(tx)) {
            Ok(bridge) => Some((Self { bridge }, ClipboardQueue(rx))),
            Err(error) => {
                tracing::warn!(%error, "clipboard unavailable; continuing without it");
                None
            }
        }
    }

    /// A fresh CLIPRDR static channel processor backed by this bridge.
    pub(super) fn channel(&self) -> CliprdrClient {
        Cliprdr::new(self.bridge.backend_factory().build_cliprdr_backend())
    }
}

impl ClipboardQueue {
    /// The next message from the OS clipboard; `None` once the bridge is gone.
    pub(super) async fn recv(&mut self) -> Option<ClipboardMessage> {
        self.0.recv().await
    }

    /// Drops what is queued now. Used before a reconnect: those messages answer the old connection's
    /// clipboard exchanges and would confuse the new one.
    pub(super) fn discard_pending(&mut self) {
        while self.0.try_recv().is_ok() {}
    }
}

/// Applies one backend message to the CLIPRDR channel and returns the bytes to send, if any.
///
/// Clipboard problems never end the session: errors are logged and the message is dropped.
pub(super) fn process_message(stage: &mut ActiveStage, message: ClipboardMessage) -> Vec<u8> {
    let Some(cliprdr) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        tracing::debug!("clipboard message dropped: no clipboard channel");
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
        ClipboardMessage::SendInitiateCopy(formats) => cliprdr.initiate_copy(&formats),
        ClipboardMessage::SendInitiateFileCopy(files) => cliprdr.initiate_file_copy(files),
        ClipboardMessage::SendFormatData(response) => cliprdr.submit_format_data(response),
        ClipboardMessage::SendInitiatePaste(format) => cliprdr.initiate_paste(format),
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
    let messages = match messages {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!(%error, "clipboard operation failed");
            return Vec::new();
        }
    };
    stage
        .process_svc_processor_messages(messages)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not encode a clipboard message");
            Vec::new()
        })
}
