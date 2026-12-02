//! The read-only FUSE mount that shows the files copied on the remote computer to local programs.
//!
//! The mount lives at `$XDG_RUNTIME_DIR/remotini/clipboard-<pid>` and is made with `fuser`'s pure-Rust mount,
//! which calls `fusermount3`. The options are read-only, `nodev`, `nosuid`, `noexec` and
//! `default_permissions`; the file system is named `remotini` with subtype `remotini-clipboard`. Files
//! are `0644` and directories `0755`, owned by the user running Remotini: file managers copy the mode along
//! with the files, so a read-only mode would make the copies read-only too. Writes fail anyway (`EROFS`).
//!
//! [`Mount::create`] runs on the clipboard-watch thread when the first file list arrives. Before mounting it
//! lazily unmounts (`fusermount3 -u -z`) and removes the `clipboard-<pid>` directories of processes that no
//! longer exist, which a crash leaves behind. Dropping the [`Mount`] unmounts it.
//!
//! The FUSE thread never blocks on the remote: a read hands its reply to [`RemoteFiles::read`] and returns, and
//! whichever thread delivers the last chunk completes it. Open files ask the kernel to keep their page cache.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation,
    INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, Request,
};

use super::remote::{Attr, Kind, ReadError, RemoteFiles};

/// How long the kernel may keep what it learned about an entry. The tree never changes, but generations
/// disappear.
const TTL: Duration = Duration::from_secs(1);

/// Entries per `readdir` call to ask for; the reply stops sooner when its buffer is full.
const READDIR_BATCH: usize = 256;

const FILE_MODE: u16 = 0o644;
const DIRECTORY_MODE: u16 = 0o755;
const BLOCK_SIZE: u32 = 4096;

/// A mounted file system. Dropping it unmounts.
pub(super) struct Mount {
    path: PathBuf,
    session: Option<BackgroundSession>,
}

impl Mount {
    /// Mounts `files` at this process's mount point.
    pub(super) fn create(files: Arc<RemoteFiles>) -> io::Result<Self> {
        let root = mount_root()?;
        remove_stale_mounts(&root);
        let path = root.join(format!("clipboard-{}", std::process::id()));
        // A leftover of this very pid is as stale as any other. A dead mount fails `stat` (`ENOTCONN`).
        if !matches!(path.try_exists(), Ok(false)) {
            unmount_lazily(&path);
        }
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let owner = fs::metadata(&path)?;
        let filesystem = RemoteFs {
            files,
            uid: owner.uid(),
            gid: owner.gid(),
        };
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::RO,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::NoExec,
            MountOption::FSName("remotini".to_owned()),
            MountOption::Subtype("remotini-clipboard".to_owned()),
            MountOption::DefaultPermissions,
        ];
        let session = fuser::spawn_mount(filesystem, &path, &config)?;
        Ok(Self {
            path,
            session: Some(session),
        })
    }

    /// The directory the file lists appear in.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // Dropping the session detaches the mount. The directory stays, to be removed at the next start,
        // if something still holds the mount.
        drop(self.session.take());
        let _ = fs::remove_dir(&self.path);
    }
}

/// `$XDG_RUNTIME_DIR/remotini`, created when missing.
fn mount_root() -> io::Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
    let root = Path::new(&runtime).join("remotini");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    Ok(root)
}

/// Unmounts and removes the `clipboard-<pid>` directories in `root` whose process is gone.
fn remove_stale_mounts(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("clipboard-"))
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own || Path::new("/proc").join(pid.to_string()).exists() {
            continue;
        }
        let path = entry.path();
        tracing::debug!(path = %path.display(), "removing a stale clipboard mount");
        unmount_lazily(&path);
        let _ = fs::remove_dir(&path);
    }
}

/// `fusermount3 -u -z`: detaches the mount now and cleans up when nothing uses it. Fails quietly when
/// there is no mount.
fn unmount_lazily(path: &Path) {
    let _ = Command::new("fusermount3")
        .args(["-u", "-q", "-z", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The read-only file system over [`RemoteFiles`].
struct RemoteFs {
    files: Arc<RemoteFiles>,
    uid: u32,
    gid: u32,
}

impl RemoteFs {
    fn file_attr(&self, attr: &Attr) -> FileAttr {
        let (perm, nlink) = match attr.kind {
            Kind::Directory => (DIRECTORY_MODE, 2),
            Kind::File => (FILE_MODE, 1),
        };
        FileAttr {
            ino: INodeNo(attr.ino),
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: attr.mtime,
            mtime: attr.mtime,
            ctime: attr.mtime,
            crtime: attr.mtime,
            kind: file_type(attr.kind),
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK_SIZE,
            flags: 0,
        }
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Directory => FileType::Directory,
        Kind::File => FileType::RegularFile,
    }
}

fn errno(error: ReadError) -> Errno {
    match error {
        ReadError::Io => Errno::EIO,
        ReadError::NotFound => Errno::ENOENT,
        ReadError::IsDirectory => Errno::EISDIR,
    }
}

impl fuser::Filesystem for RemoteFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let attr = name
            .to_str()
            .and_then(|name| self.files.lookup(parent.0, name));
        match attr {
            Some(attr) => reply.entry(&TTL, &self.file_attr(&attr), Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.files.getattr(ino.0) {
            Some(attr) => reply.attr(&TTL, &self.file_attr(&attr)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.files.getattr(ino.0) {
            Some(Attr {
                kind: Kind::Directory,
                ..
            }) => reply.opened(FileHandle(0), FopenFlags::empty()),
            Some(_) => reply.error(Errno::ENOTDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        // Offsets: 1 is ".", 2 is "..", and the entries follow from 3.
        // ".." is only informative: the root stands in for every parent.
        let dots = [(ino.0, "."), (super::remote::ROOT, "..")];
        for (position, (entry, name)) in (1..).zip(dots) {
            if offset < position && reply.add(INodeNo(entry), position, FileType::Directory, name) {
                reply.ok();
                return;
            }
        }
        let from = usize::try_from(offset.saturating_sub(2)).unwrap_or(usize::MAX);
        let Some(entries) = self.files.readdir(ino.0, from, READDIR_BATCH) else {
            reply.error(Errno::ENOTDIR);
            return;
        };
        for (position, entry) in (from as u64 + 3..).zip(entries) {
            if reply.add(
                INodeNo(entry.ino),
                position,
                file_type(entry.kind),
                &entry.name,
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            reply.error(Errno::EROFS);
            return;
        }
        match self.files.getattr(ino.0) {
            Some(Attr {
                kind: Kind::File, ..
            }) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Some(_) => reply.error(Errno::EISDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.files.read(
            ino.0,
            offset,
            size,
            Box::new(move |result| match result {
                Ok(data) => reply.data(&data),
                Err(error) => reply.error(errno(error)),
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use ironrdp::cliprdr::pdu::{ClipboardFileAttributes, FileContentsResponse, FileDescriptor};
    use tokio::sync::mpsc::unbounded_channel;

    use super::super::Outgoing;
    use super::*;

    /// Mounts for real: needs `fusermount3`, `/dev/fuse` and `XDG_RUNTIME_DIR`.
    #[test]
    #[ignore = "needs FUSE"]
    fn the_mount_shows_and_reads_files() {
        let (queue, mut requests) = unbounded_channel();
        let files = Arc::new(RemoteFiles::new(queue));
        files.connection_started(1);
        let content: Vec<u8> = (0..=255).cycle().take(1_500_000).collect();
        let served = content.clone();
        let remote = Arc::clone(&files);
        // The remote computer: answers range requests from `served`.
        std::thread::spawn(move || {
            while let Some(Outgoing::RequestFileContents { request, .. }) = requests.blocking_recv()
            {
                let start = request.position as usize;
                let end = start + request.requested_size as usize;
                remote.handle_response(&FileContentsResponse::new_data_response(
                    request.stream_id,
                    served[start..end].to_vec(),
                ));
            }
        });

        let mut data = FileDescriptor::new("data.bin");
        data.relative_path = Some("dir".to_owned());
        data.file_size = Some(content.len() as u64);
        let published = files.publish(
            1,
            &[
                FileDescriptor::new("dir").with_attributes(ClipboardFileAttributes::DIRECTORY),
                data,
            ],
            None,
        );
        let mount = Mount::create(Arc::clone(&files)).unwrap();
        let file = mount
            .path()
            .join(published.number.to_string())
            .join("dir/data.bin");
        assert_eq!(fs::metadata(&file).unwrap().len(), content.len() as u64);
        assert_eq!(fs::read(&file).unwrap(), content);
        assert!(fs::OpenOptions::new().write(true).open(&file).is_err());
        files.shutdown();
        let path = mount.path().to_owned();
        drop(mount);
        assert!(!path.exists());
    }
}
