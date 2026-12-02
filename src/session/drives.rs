//! Shared folders: local directories the remote computer sees as drives, through device
//! redirection (RDPDR).
//!
//! IronRDP's Unix backend serves a single directory, so each folder gets a backend of its own.
//! File I/O blocks, and a slow file system (a network mount) can take seconds to answer, so each
//! backend lives on a worker thread of its own: [`Folders`] queues each request with the worker
//! of the folder it names and answers nothing at once. The worker files the answers and wakes the
//! session loop, which sends them ([`DriveCompletions`]). A folder that hangs holds up only its
//! own requests. A fresh set is built for every connection: the server forgets its open files
//! when the connection ends, and dropping [`Folders`] ends the workers, which close them.
//!
//! Before each connection, [`existing`] checks that the folders are there, while the TCP
//! connection opens. Each check runs on a thread of its own and gets [`CHECK_TIMEOUT`]: a hung
//! mount must not hold up the handshake, so a folder that doesn't answer in time isn't shared.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp::core::impl_as_any;
use ironrdp::pdu::PduResult;
use ironrdp::rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest, NtStatus,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp::rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp::rdpdr::{Rdpdr, RdpdrBackend};
use ironrdp::svc::SvcMessage;
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use tokio::sync::Notify;

use crate::sync::LockExt as _;

/// A local directory offered to the remote computer as a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFolder {
    /// What the remote computer calls the drive: `\\tsclient\NAME`, "NAME on CLIENT" in File
    /// Explorer.
    pub name: String,
    pub path: PathBuf,
}

/// Whether `path` can be sent to the remote computer; the error is a message for the user.
pub fn check_path(path: &Path) -> Result<(), String> {
    match path.to_str() {
        Some(_) => Ok(()),
        None => Err(format!(
            "Can't share {}: its name isn't valid UTF-8",
            path.display()
        )),
    }
}

/// Wakes the session loop when answers to drive requests are ready to send. The loop then takes
/// them with [`Rdpdr::poll_deferred_messages`].
pub(super) type DriveCompletions = Arc<Notify>;

/// The device redirection channel that announces those of `folders` that can be shared and
/// serves them; `None` if none can.
pub(super) fn channel(folders: &[SharedFolder], computer_name: String) -> Option<Rdpdr> {
    let backends = usable(folders);
    if backends.is_empty() {
        return None;
    }
    let drives = (1..)
        .zip(backends.iter().map(|(name, _)| name.clone()))
        .collect();
    match Folders::start(backends) {
        Ok(folders) => Some(Rdpdr::new(Box::new(folders), computer_name).with_drives(Some(drives))),
        Err(error) => {
            tracing::warn!(%error, "could not start the shared folders thread; not sharing folders");
            None
        }
    }
}

/// What wakes the session loop when the shared folders of `rdpdr` have answers; `None` if it
/// serves no folders.
pub(super) fn completions(rdpdr: &Rdpdr) -> Option<DriveCompletions> {
    let folders = rdpdr.downcast_backend::<Folders>()?;
    Some(Arc::clone(&folders.done.ready))
}

/// How long a folder has to show it is there before a connection goes ahead without it.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The result of [`existing`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Existing {
    /// The folders that are there, to share.
    pub found: Vec<SharedFolder>,
    /// The names of those that aren't, or that didn't answer in time.
    pub missing: Vec<String>,
}

/// Sorts `folders` by whether they are directories, checked off the calling thread: one thread
/// per folder, all within [`CHECK_TIMEOUT`]. A folder that doesn't answer in time counts as
/// missing; its thread is left to finish on its own.
pub(super) async fn existing(folders: &[SharedFolder]) -> Existing {
    existing_with(folders, |path| path.is_dir(), CHECK_TIMEOUT).await
}

async fn existing_with(
    folders: &[SharedFolder],
    is_dir: fn(&Path) -> bool,
    timeout: Duration,
) -> Existing {
    let checks: Vec<_> = folders
        .iter()
        .map(|folder| {
            let (answer, answered) = tokio::sync::oneshot::channel();
            let path = folder.path.clone();
            let spawned = std::thread::Builder::new()
                .name("rdp-drive-check".into())
                .spawn(move || {
                    let _ = answer.send(is_dir(&path));
                });
            if let Err(error) = &spawned {
                tracing::warn!(%error, "could not check a shared folder");
            }
            (folder, spawned.ok().map(|_| answered))
        })
        .collect();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut existing = Existing::default();
    for (folder, answered) in checks {
        // `None` when the check didn't answer in time.
        let found = match answered {
            Some(answered) => tokio::time::timeout_at(deadline, answered)
                .await
                .ok()
                .map(|found| found.unwrap_or(false)),
            None => Some(false),
        };
        match found {
            Some(true) => {
                existing.found.push(folder.clone());
                continue;
            }
            Some(false) => {
                tracing::warn!(path = ?folder.path, "not sharing a folder that isn't there");
            }
            None => tracing::warn!(path = ?folder.path, "not sharing a folder that doesn't answer"),
        }
        existing.missing.push(folder.name.trim().to_owned());
    }
    existing
}

/// The folders that can be shared, with their names and backends. Their device IDs are their
/// positions counted from 1 (0 is reserved). A folder whose path or name can't be sent is left
/// out with a warning. Touches no file: [`existing`] checks that the folders are there.
fn usable(folders: &[SharedFolder]) -> Vec<(String, NixRdpdrBackend)> {
    let mut usable = Vec::new();
    for SharedFolder { name, path } in folders {
        let name = name.trim();
        let Some(base) = path.to_str() else {
            tracing::warn!(?path, "not sharing a folder whose path isn't UTF-8");
            continue;
        };
        // IronRDP replaces the characters Windows refuses in a drive name, NUL among them.
        if name.is_empty() {
            tracing::warn!(path = base, "not sharing a folder without a name");
            continue;
        }
        tracing::info!(name, path = base, "sharing a folder");
        usable.push((name.to_owned(), NixRdpdrBackend::new(base.to_owned())));
    }
    usable
}

/// A request for a folder's worker, tagged with the channel generation it belongs to.
enum Job {
    Io(ServerDriveIoRequest),
    Control(DecodedDeviceControlRequest<AnyIoCtlCode>),
    /// The channel restarted, and the server forgot its open files: close them.
    Reset,
}

/// Answers the workers have ready, and how they wake the session loop.
#[derive(Debug, Default)]
struct Done {
    messages: Mutex<Vec<(u64, SvcMessage)>>,
    ready: Arc<Notify>,
}

/// The session side of the shared folders: hands requests to the workers and their answers to
/// the channel.
#[derive(Debug)]
struct Folders {
    /// Each folder's name and its worker's queue; device ID 1 is the first.
    folders: Vec<(String, mpsc::Sender<(u64, Job)>)>,
    done: Arc<Done>,
    /// Counts channel restarts. Answers to requests from before the latest one are dropped: the
    /// server no longer waits for them.
    generation: u64,
}

impl Folders {
    fn start(backends: Vec<(String, NixRdpdrBackend)>) -> std::io::Result<Self> {
        let done = Arc::new(Done::default());
        let mut folders = Vec::with_capacity(backends.len());
        for (name, backend) in backends {
            let (jobs, receiver) = mpsc::channel();
            let worker_done = Arc::clone(&done);
            std::thread::Builder::new()
                .name("rdp-drive".into())
                .spawn(move || serve(backend, &receiver, &worker_done))?;
            folders.push((name, jobs));
        }
        Ok(Self {
            folders,
            done,
            generation: 0,
        })
    }

    /// The name and queue of the folder announced as `device_id`.
    fn folder(&self, device_id: u32) -> Option<&(String, mpsc::Sender<(u64, Job)>)> {
        let index = usize::try_from(device_id.checked_sub(1)?).ok()?;
        self.folders.get(index)
    }

    /// Queues `job` with the worker of `device_id`. The channel passes on requests for announced
    /// devices only, so there always is one.
    fn queue(&self, device_id: u32, job: Job) {
        if let Some((_, jobs)) = self.folder(device_id) {
            // A worker only ends once its sender is dropped.
            let _ = jobs.send((self.generation, job));
        }
    }
}

/// A folder's worker: serves its requests until the session side goes away. Dropping the backend
/// then closes the files the server left open.
fn serve(mut backend: NixRdpdrBackend, jobs: &mpsc::Receiver<(u64, Job)>, done: &Done) {
    while let Ok((generation, job)) = jobs.recv() {
        let answers = match job {
            Job::Io(request) => backend.handle_drive_io_request(request),
            Job::Control(request) => backend.handle_drive_device_control(request),
            Job::Reset => backend.reset().map(|()| Vec::new()),
        };
        match answers {
            Ok(answers) if answers.is_empty() => {}
            Ok(answers) => {
                done.messages
                    .locked()
                    .extend(answers.into_iter().map(|answer| (generation, answer)));
                done.ready.notify_one();
            }
            Err(error) => tracing::warn!(%error, "a shared folder request failed"),
        }
    }
}

impl_as_any!(Folders);

impl RdpdrBackend for Folders {
    fn reset(&mut self) -> PduResult<()> {
        self.generation += 1;
        for (_, jobs) in &self.folders {
            let _ = jobs.send((self.generation, Job::Reset));
        }
        Ok(())
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        if let Some((name, _)) = self.folder(pdu.device_id) {
            if pdu.result_code == NtStatus::SUCCESS {
                tracing::info!(name, "the server accepted a shared folder");
            } else {
                tracing::warn!(name, result = ?pdu.result_code, "the server refused a shared folder");
            }
        }
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        // No smart card is announced, so the channel never passes one on.
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.queue(io_request(&req).device_id, Job::Io(req));
        Ok(Vec::new())
    }

    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.queue(req.request.header.device_id, Job::Control(req));
        Ok(Vec::new())
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let current = self.generation;
        Ok(std::mem::take(&mut *self.done.messages.locked())
            .into_iter()
            .filter(|&(generation, _)| generation == current)
            .map(|(_, message)| message)
            .collect())
    }
}

/// The header every drive request carries, which names its device.
fn io_request(req: &ServerDriveIoRequest) -> &DeviceIoRequest {
    use ServerDriveIoRequest as R;
    match req {
        R::ServerCreateDriveRequest(r) => &r.device_io_request,
        R::ServerDriveQueryInformationRequest(r) => &r.device_io_request,
        R::DeviceCloseRequest(r) => &r.device_io_request,
        R::ServerDriveQueryDirectoryRequest(r) => &r.device_io_request,
        R::ServerDriveNotifyChangeDirectoryRequest(r) => &r.device_io_request,
        R::ServerDriveQueryVolumeInformationRequest(r) => &r.device_io_request,
        R::DeviceControlRequest(r) => &r.header,
        R::DeviceReadRequest(r) => &r.device_io_request,
        R::DeviceWriteRequest(r) => &r.device_io_request,
        R::DeviceFlushBuffersRequest(r) => &r.device_io_request,
        R::ServerDriveSetInformationRequest(r) => &r.device_io_request,
        R::ServerDriveLockControlRequest(r) => &r.device_io_request,
        R::ServerDriveQuerySecurityRequest(r) => &r.device_io_request,
        R::ServerDriveSetSecurityRequest(r) => &r.device_io_request,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ironrdp::rdpdr::pdu::efs::{
        CreateDisposition, CreateOptions, DesiredAccess, DeviceCreateRequest, FileAttributes,
        MajorFunction, MinorFunction, SharedAccess,
    };

    use super::*;

    fn folder(name: &str, path: impl Into<PathBuf>) -> SharedFolder {
        SharedFolder {
            name: name.to_owned(),
            path: path.into(),
        }
    }

    #[test]
    fn numbers_usable_folders_and_skips_the_rest() {
        let dir = std::env::temp_dir();
        let usable = usable(&[
            folder(" Temp ", &dir),
            folder("  ", &dir),
            folder("Again", &dir),
        ]);
        let names: Vec<&str> = usable.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["Temp", "Again"]);
    }

    #[tokio::test]
    async fn sorts_folders_by_whether_they_are_there() {
        let dir = std::env::temp_dir();
        let existing = existing(&[
            folder("Temp", &dir),
            folder(" Gone ", dir.join("remotini-no-such-folder")),
        ])
        .await;
        assert_eq!(
            existing,
            Existing {
                found: vec![folder("Temp", &dir)],
                missing: vec!["Gone".into()],
            }
        );
    }

    #[tokio::test]
    async fn a_folder_that_hangs_is_left_out_in_time() {
        fn hangs(_: &Path) -> bool {
            std::thread::sleep(Duration::from_secs(5));
            true
        }
        let started = std::time::Instant::now();
        let existing = existing_with(
            &[folder("Stale", "/mnt/stale")],
            hangs,
            Duration::from_millis(50),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(existing.missing, ["Stale"]);
    }

    #[test]
    fn channel_only_with_usable_folders() {
        assert!(channel(&[], "c".into()).is_none());
        let rdpdr = channel(&[folder("Temp", std::env::temp_dir())], "c".into()).unwrap();
        assert!(completions(&rdpdr).is_some());
        let noop = Rdpdr::new(Box::new(ironrdp::rdpdr::NoopRdpdrBackend), "c".into());
        assert!(completions(&noop).is_none());
    }

    fn open_root(device_id: u32, completion_id: u32) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
            device_io_request: DeviceIoRequest {
                device_id,
                file_id: 0,
                completion_id,
                major_function: MajorFunction::Create,
                minor_function: MinorFunction::from(0),
            },
            desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY,
            allocation_size: 0,
            file_attributes: FileAttributes::FILE_ATTRIBUTE_DIRECTORY,
            shared_access: SharedAccess::FILE_SHARE_READ,
            create_disposition: CreateDisposition::FILE_OPEN,
            create_options: CreateOptions::FILE_DIRECTORY_FILE,
            path: String::new(),
        })
    }

    /// Waits until the workers filed `count` answers, for at most a second.
    fn wait_for(folders: &Folders, count: usize) {
        for _ in 0..200 {
            if folders.done.messages.locked().len() >= count {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for the worker to answer, then takes the answers.
    fn answers(folders: &mut Folders, count: usize) -> Vec<SvcMessage> {
        wait_for(folders, count);
        folders.poll_deferred_messages().unwrap()
    }

    #[test]
    fn answers_come_from_the_worker_and_stale_ones_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = Folders::start(usable(&[folder("Temp", dir.path())])).unwrap();

        let now = folders.handle_drive_io_request(open_root(1, 7)).unwrap();
        assert!(now.is_empty(), "nothing is answered on the session thread");
        assert_eq!(answers(&mut folders, 1).len(), 1);

        // An answer that arrives after the channel restarted is no longer wanted.
        folders.handle_drive_io_request(open_root(1, 8)).unwrap();
        wait_for(&folders, 1);
        folders.reset().unwrap();
        assert!(folders.poll_deferred_messages().unwrap().is_empty());

        folders.handle_drive_io_request(open_root(1, 9)).unwrap();
        assert_eq!(answers(&mut folders, 1).len(), 1);
    }
}
