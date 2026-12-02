//! The CLIPRDR backend of one connection: the bridge's backend plus the local files offered to the remote.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use ironrdp::cliprdr::MAX_LOCKED_FILE_LISTS;
use ironrdp::cliprdr::backend::CliprdrBackend;
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp::core::impl_as_any;
use tokio::sync::mpsc::UnboundedSender;

use super::files::LocalFileSource;
use super::remote::RemoteFiles;
use super::{Outgoing, ReaderMessage, WatchMessage};

/// Who made a Format Data Request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Paste {
    /// The bridge, for a local program pasting.
    Bridge,
    /// This backend, for the files the remote copied.
    FileList,
}

/// What this client adds to the bridge's capabilities when it can offer files.
const FILE_CAPABILITIES: ClipboardGeneralCapabilityFlags =
    ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
        .union(ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS)
        .union(ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA)
        .union(ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED);

/// How a connection reaches the file threads: the reader of local files, the remote's files (the shared tree
/// and cache), and the thread that offers them.
#[derive(Debug)]
pub(super) struct FileLink {
    pub(super) reader: Sender<ReaderMessage>,
    pub(super) remote: Arc<RemoteFiles>,
    pub(super) watch: Sender<WatchMessage>,
}

/// Wraps the bridge's backend for one connection. Everything goes to the bridge; on top of that it offers
/// files and answers the remote's requests for their contents, on the reader thread, and takes the files the
/// remote copies.
#[derive(Debug)]
pub(super) struct FilesBackend {
    inner: Box<dyn CliprdrBackend>,
    connection: u64,
    /// `None` when files cannot be offered in either direction.
    files: Option<FileLink>,
    replies: UnboundedSender<Outgoing>,
    negotiated: ClipboardGeneralCapabilityFlags,
    local_files: LocalFiles,
    /// Who asked for each unanswered Format Data Request, oldest first: the same queue `Cliprdr` pairs the
    /// responses with, so that the answer to the file list never reaches the bridge.
    pastes: VecDeque<Paste>,
    /// Set while `Cliprdr::initiate_paste` runs: a response reported meanwhile fails the request being made.
    initiating: bool,
}

impl_as_any!(FilesBackend);

impl FilesBackend {
    pub(super) fn new(
        inner: Box<dyn CliprdrBackend>,
        connection: u64,
        files: Option<FileLink>,
        replies: UnboundedSender<Outgoing>,
    ) -> Self {
        Self {
            inner,
            connection,
            files,
            replies,
            negotiated: ClipboardGeneralCapabilityFlags::empty(),
            local_files: LocalFiles::default(),
            pastes: VecDeque::new(),
            initiating: false,
        }
    }

    /// The remote's files, if they can be offered.
    pub(super) fn remote(&self) -> Option<&Arc<RemoteFiles>> {
        self.files.as_ref().map(|link| &link.remote)
    }

    /// Records a Format Data Request about to be made by `paste`; call [`Self::paste_made`] after it.
    pub(super) fn paste_starting(&mut self, paste: Paste) {
        self.pastes.push_back(paste);
        self.initiating = true;
    }

    /// Ends [`Self::paste_starting`]. A request that failed before it was sent has no response coming.
    pub(super) fn paste_made(&mut self, sent: bool) {
        self.initiating = false;
        if !sent {
            self.pastes.pop_back();
        }
    }

    /// Who the next response answers: the request being made when `Cliprdr` fails it locally, else the
    /// oldest one.
    fn answered(&mut self) -> Option<Paste> {
        if self.initiating {
            self.initiating = false;
            self.pastes.pop_back()
        } else {
            self.pastes.pop_front()
        }
    }

    /// Tells late answers from this connection apart from the next one's.
    pub(super) fn connection(&self) -> u64 {
        self.connection
    }

    /// The capabilities both sides agreed on.
    pub(super) fn negotiated(&self) -> ClipboardGeneralCapabilityFlags {
        self.negotiated
    }

    /// Records a Format List that went out, with the files it offers if any.
    pub(super) fn offer(&mut self, source: Option<Arc<LocalFileSource>>) {
        self.local_files.offer(source);
    }

    fn reply(&self, response: FileContentsResponse<'static>) {
        // Fails only once the session is gone.
        let _ = self.replies.send(Outgoing::FileContents {
            connection: self.connection,
            response,
        });
    }
}

impl CliprdrBackend for FilesBackend {
    fn temporary_directory(&self) -> &str {
        self.inner.temporary_directory()
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        let capabilities = self.inner.client_capabilities();
        if self.files.is_some() {
            capabilities | FILE_CAPABILITIES
        } else {
            capabilities
        }
    }

    fn on_ready(&mut self) {
        self.inner.on_ready();
    }

    fn on_request_format_list(&mut self) {
        self.inner.on_request_format_list();
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.local_files.acknowledge(ok);
        self.inner.on_format_list_response(ok);
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        self.negotiated = capabilities;
        self.inner.on_process_negotiated_capabilities(capabilities);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.inner.on_remote_copy(available_formats);
        if self.files.is_none()
            || !self
                .negotiated
                .contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED)
        {
            return;
        }
        if let Some(format) = file_list_format(available_formats) {
            // `Cliprdr` is in the middle of the Format List; the session thread asks for the list.
            let _ = self.replies.send(Outgoing::FetchFileList {
                connection: self.connection,
                format,
            });
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        // `Cliprdr` reports a failed or unreadable file list here; the answer is not for the bridge.
        if self.answered() == Some(Paste::FileList) {
            tracing::debug!("the remote could not provide its file list");
            return;
        }
        self.inner.on_format_data_response(response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let Some(source) = self.local_files.source_for(&request) else {
            tracing::debug!(
                stream_id = request.stream_id,
                "file contents requested with no local files"
            );
            self.reply(FileContentsResponse::new_error(request.stream_id));
            return;
        };
        let stream_id = request.stream_id;
        let sent = self.files.as_ref().is_some_and(|link| {
            link.reader
                .send(ReaderMessage::Read {
                    connection: self.connection,
                    source,
                    request,
                })
                .is_ok()
        });
        if !sent {
            self.reply(FileContentsResponse::new_error(stream_id));
        }
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(link) = &self.files
            && link.remote.handle_response(&response)
        {
            return;
        }
        self.inner.on_file_contents_response(response);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.local_files.lock(data_id.0);
        self.inner.on_lock(data_id);
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.local_files.unlock(data_id.0);
        self.inner.on_unlock(data_id);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.inner.on_remote_file_list(files, clip_data_id);
        self.answered();
        let Some(link) = &self.files else {
            return;
        };
        if files.is_empty() {
            return;
        }
        let published = link.remote.publish(self.connection, files, clip_data_id);
        // Mounting and setting the selection take time; the clipboard-watch thread does them.
        let _ = link.watch.send(WatchMessage::Publish(published));
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_cleared(clip_data_ids);
    }

    fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_expired(clip_data_ids);
    }

    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    fn elapsed_ms(&self, since: u64) -> u64 {
        self.inner.elapsed_ms(since)
    }
}

/// The format of the remote's file list among the formats of a copy, recognized by name.
fn file_list_format(formats: &[ClipboardFormat]) -> Option<ClipboardFormatId> {
    formats
        .iter()
        .find(|format| {
            format
                .name
                .as_ref()
                .is_some_and(|name| name.value() == ClipboardFormatName::FILE_LIST.value())
        })
        .map(|format| format.id)
}

/// The local files the remote can ask for: those of the latest Format List sent, plus the snapshots the
/// remote locked.
///
/// This mirrors what `Cliprdr` keeps, because `Cliprdr` validates each `FileContentsRequest` against its own
/// lists before passing it on: the latest file list sent (replaced by every Format List and cleared when the
/// remote rejects one), and a snapshot of it for each Lock. Windows can lock a list before it acknowledges it,
/// so the current list is the one sent, not the one acknowledged.
#[derive(Debug, Default)]
struct LocalFiles {
    /// The files of the latest Format List sent; `None` when it offered none.
    current: Option<Arc<LocalFileSource>>,
    locked: HashMap<u32, Arc<LocalFileSource>>,
}

impl LocalFiles {
    /// Records a Format List sent to the remote, with the files it offers if any.
    fn offer(&mut self, source: Option<Arc<LocalFileSource>>) {
        self.current = source;
    }

    /// Handles a Format List Response. A rejection clears the files, as in `Cliprdr`.
    fn acknowledge(&mut self, accepted: bool) {
        if !accepted {
            self.current = None;
        }
    }

    fn lock(&mut self, clip_data_id: u32) {
        // Locks also arrive when there are no local files.
        let Some(current) = self.current.as_ref() else {
            return;
        };
        // `Cliprdr` evicts its oldest snapshot past the same bound and reports it with `on_unlock` first,
        // so this only guards against the two disagreeing.
        if MAX_LOCKED_FILE_LISTS <= self.locked.len() && !self.locked.contains_key(&clip_data_id) {
            tracing::debug!(
                clip_data_id,
                "too many locked local file lists; not snapshotting this one"
            );
            return;
        }
        self.locked.insert(clip_data_id, Arc::clone(current));
    }

    fn unlock(&mut self, clip_data_id: u32) {
        self.locked.remove(&clip_data_id);
    }

    /// The files a request is about: the snapshot of its lock, else the current list. Without a snapshot
    /// for its `clipDataId`, `Cliprdr` validated the request against the current list.
    fn source_for(&self, request: &FileContentsRequest) -> Option<Arc<LocalFileSource>> {
        request
            .data_id
            .and_then(|data_id| self.locked.get(&data_id))
            .or(self.current.as_ref())
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ironrdp::cliprdr::pdu::FileContentsFlags;
    use tokio::sync::mpsc::unbounded_channel;

    use super::super::initiate_paste;
    use super::*;
    use ironrdp::cliprdr::pdu::{
        Capabilities, ClipboardPdu, ClipboardProtocolVersion, FormatList, FormatListResponse,
    };
    use ironrdp::cliprdr::{Cliprdr, CliprdrClient};
    use ironrdp::svc::SvcProcessor as _;

    /// The bridge's backend, counting the Format Data Responses it is given.
    #[derive(Debug)]
    struct Bridge(Arc<AtomicUsize>);

    impl_as_any!(Bridge);

    impl CliprdrBackend for Bridge {
        fn temporary_directory(&self) -> &str {
            "/tmp"
        }
        fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
            ClipboardGeneralCapabilityFlags::empty()
        }
        fn on_ready(&mut self) {}
        fn on_request_format_list(&mut self) {}
        fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
        fn on_remote_copy(&mut self, _: &[ClipboardFormat]) {}
        fn on_format_data_request(&mut self, _: FormatDataRequest) {}
        fn on_format_data_response(&mut self, _: FormatDataResponse<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
        fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
        fn on_lock(&mut self, _: LockDataId) {}
        fn on_unlock(&mut self, _: LockDataId) {}
    }

    /// A backend without file threads, and the count of responses that reached the bridge.
    fn backend() -> (FilesBackend, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let (replies, _) = unbounded_channel();
        let backend = FilesBackend::new(Box::new(Bridge(Arc::clone(&count))), 1, None, replies);
        (backend, count)
    }

    fn paste(backend: &mut FilesBackend, paste: Paste) {
        backend.paste_starting(paste);
        backend.paste_made(true);
    }

    fn failure(backend: &mut FilesBackend) {
        backend.on_format_data_response(FormatDataResponse::new_error());
    }

    #[test]
    fn responses_reach_whoever_asked_in_order() {
        let (mut backend, bridge) = backend();
        paste(&mut backend, Paste::Bridge);
        paste(&mut backend, Paste::FileList);
        failure(&mut backend);
        assert_eq!(bridge.load(Ordering::Relaxed), 1);
        // The file list's failure (or an unreadable list) is not the bridge's.
        backend.on_format_data_response(FormatDataResponse::new_data(b"not a file list".to_vec()));
        assert_eq!(bridge.load(Ordering::Relaxed), 1);

        // A file list that arrives answers its own request.
        paste(&mut backend, Paste::FileList);
        paste(&mut backend, Paste::Bridge);
        backend.on_remote_file_list(&[], None);
        failure(&mut backend);
        assert_eq!(bridge.load(Ordering::Relaxed), 2);
        assert!(backend.pastes.is_empty());
    }

    /// Encodes a PDU from the remote.
    fn pdu(pdu: ClipboardPdu<'_>) -> Vec<u8> {
        ironrdp::core::encode_vec(&pdu).unwrap()
    }

    /// A real `Cliprdr` over [`FilesBackend`], past initialization, holding a remote copy with files.
    fn channel() -> (CliprdrClient, Arc<AtomicUsize>) {
        let (backend, bridge) = backend();
        let mut cliprdr = Cliprdr::new(Box::new(backend));
        let capabilities = Capabilities::new(
            ClipboardProtocolVersion::V2,
            ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES,
        );
        cliprdr
            .process(&pdu(ClipboardPdu::Capabilities(capabilities)))
            .unwrap();
        cliprdr.process(&pdu(ClipboardPdu::MonitorReady)).unwrap();
        cliprdr
            .process(&pdu(ClipboardPdu::FormatListResponse(
                FormatListResponse::Ok,
            )))
            .unwrap();
        assert!(cliprdr.is_ready());
        let formats = [
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(FILE_LIST)
                .with_name(ClipboardFormatName::new_static("FileGroupDescriptorW")),
        ];
        let list = FormatList::new_unicode(&formats, true).unwrap();
        cliprdr
            .process(&pdu(ClipboardPdu::FormatList(list)))
            .unwrap();
        (cliprdr, bridge)
    }

    const FILE_LIST: ClipboardFormatId = ClipboardFormatId(0xC0FE);

    fn remote_failure(cliprdr: &mut CliprdrClient) {
        let response = ClipboardPdu::FormatDataResponse(FormatDataResponse::new_error());
        cliprdr.process(&pdu(response)).unwrap();
    }

    #[test]
    fn the_channel_and_the_backend_pair_responses_alike() {
        let (mut cliprdr, bridge) = channel();
        let text = ClipboardFormatId::CF_UNICODETEXT;
        initiate_paste(&mut cliprdr, text, Paste::Bridge).unwrap();
        initiate_paste(&mut cliprdr, FILE_LIST, Paste::FileList).unwrap();
        initiate_paste(&mut cliprdr, text, Paste::Bridge).unwrap();
        remote_failure(&mut cliprdr);
        assert_eq!(bridge.load(Ordering::Relaxed), 1);
        remote_failure(&mut cliprdr);
        assert_eq!(
            bridge.load(Ordering::Relaxed),
            1,
            "the file list's failure is not the bridge's"
        );
        remote_failure(&mut cliprdr);
        assert_eq!(bridge.load(Ordering::Relaxed), 2);

        // Past the channel's limit of 64 unanswered requests, it fails the new one at once.
        initiate_paste(&mut cliprdr, FILE_LIST, Paste::FileList).unwrap();
        for _ in 1..64 {
            initiate_paste(&mut cliprdr, text, Paste::Bridge).unwrap();
        }
        assert_eq!(bridge.load(Ordering::Relaxed), 2);
        initiate_paste(&mut cliprdr, text, Paste::Bridge).unwrap();
        assert_eq!(
            bridge.load(Ordering::Relaxed),
            3,
            "the refused paste is the bridge's"
        );
        // The oldest request is still the file list.
        remote_failure(&mut cliprdr);
        assert_eq!(bridge.load(Ordering::Relaxed), 3);
        remote_failure(&mut cliprdr);
        assert_eq!(bridge.load(Ordering::Relaxed), 4);
        let files = cliprdr.downcast_backend::<FilesBackend>().unwrap();
        assert!(files.pastes.iter().all(|paste| *paste == Paste::Bridge));

        // Not ready: nothing is sent and nothing recorded.
        let (backend, _) = backend();
        let mut cold = Cliprdr::new(Box::new(backend));
        assert!(initiate_paste(&mut cold, text, Paste::Bridge).is_err());
        let backend = cold.downcast_backend::<FilesBackend>().unwrap();
        assert!(backend.pastes.is_empty());
    }

    #[test]
    fn a_request_failed_while_it_is_made_is_the_new_one() {
        let (mut backend, bridge) = backend();
        paste(&mut backend, Paste::FileList);
        // `Cliprdr` refuses the bridge's paste at once (too many unanswered) and reports it.
        backend.paste_starting(Paste::Bridge);
        failure(&mut backend);
        backend.paste_made(true);
        assert_eq!(bridge.load(Ordering::Relaxed), 1);
        failure(&mut backend);
        assert_eq!(bridge.load(Ordering::Relaxed), 1);

        // A request that was never sent expects no answer.
        backend.paste_starting(Paste::FileList);
        backend.paste_made(false);
        failure(&mut backend);
        assert_eq!(bridge.load(Ordering::Relaxed), 2);
    }

    fn source() -> Option<Arc<LocalFileSource>> {
        Some(Arc::new(LocalFileSource::default()))
    }

    fn request(data_id: Option<u32>) -> FileContentsRequest {
        FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id,
        }
    }

    fn same(a: &Option<Arc<LocalFileSource>>, b: &Option<Arc<LocalFileSource>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    #[test]
    fn the_latest_list_sent_is_served() {
        let (first, second) = (source(), source());
        let mut files = LocalFiles::default();
        files.offer(first.clone());
        assert!(same(&files.source_for(&request(None)), &first));
        files.offer(second.clone());
        files.acknowledge(true);
        assert!(same(&files.source_for(&request(None)), &second));
        // A list without files clears them.
        files.offer(None);
        assert!(files.source_for(&request(None)).is_none());
    }

    #[test]
    fn a_rejected_list_leaves_no_files() {
        let mut files = LocalFiles::default();
        files.offer(source());
        files.acknowledge(false);
        assert!(files.source_for(&request(None)).is_none());
    }

    #[test]
    fn a_lock_before_the_acknowledgement_snapshots_the_list_sent() {
        let (first, second) = (source(), source());
        let mut files = LocalFiles::default();
        files.offer(first.clone());
        files.acknowledge(true);
        files.lock(0);
        files.offer(second.clone());
        files.lock(1);
        files.unlock(0);
        files.acknowledge(true);

        assert!(same(&files.source_for(&request(Some(1))), &second));
        assert!(same(&files.source_for(&request(Some(0))), &second));
    }

    #[test]
    fn locks_keep_their_snapshot() {
        let (first, second) = (source(), source());
        let mut files = LocalFiles::default();
        files.offer(first.clone());
        files.lock(5);
        files.offer(second.clone());

        assert!(same(&files.source_for(&request(Some(5))), &first));
        assert!(same(&files.source_for(&request(Some(6))), &second));
        files.unlock(5);
        assert!(same(&files.source_for(&request(Some(5))), &second));
    }

    #[test]
    fn locks_without_files_are_ignored() {
        let mut files = LocalFiles::default();
        files.lock(1);
        assert!(files.locked.is_empty());
    }

    #[test]
    fn the_file_list_format_is_found_by_name() {
        let formats = [
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(ClipboardFormatId::new(0xC0FE))
                .with_name(ClipboardFormatName::new_static("FileGroupDescriptorW")),
            ClipboardFormat::new(ClipboardFormatId::new(0xC0FF))
                .with_name(ClipboardFormatName::new_static("Other")),
        ];
        assert_eq!(
            file_list_format(&formats),
            Some(ClipboardFormatId::new(0xC0FE))
        );
        assert_eq!(file_list_format(&formats[..1]), None);
        assert_eq!(file_list_format(&formats[2..]), None);
    }

    #[test]
    fn locks_are_bounded() {
        let mut files = LocalFiles::default();
        files.offer(source());
        for id in 0..MAX_LOCKED_FILE_LISTS as u32 + 5 {
            files.lock(id);
        }
        assert_eq!(files.locked.len(), MAX_LOCKED_FILE_LISTS);
        files.lock(0);
        assert_eq!(files.locked.len(), MAX_LOCKED_FILE_LISTS);
    }
}
