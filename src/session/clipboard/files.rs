//! Local files offered to the remote computer: reading the `text/uri-list` clipboard format, walking the
//! copied paths into a file list, and answering `FileContentsRequest`s from the disk.
//!
//! This is the Unix counterpart of `ironrdp-cliprdr-native`'s Windows `file_list` module.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, MAX_FILE_COUNT,
};

/// Largest chunk answered to a single `RANGE` request. A short answer is valid; the remote asks again for the
/// rest.
const MAX_FILE_CONTENTS_CHUNK: u32 = 1024 * 1024;

/// Longest wire file name, in characters, excluding the terminator (`cFileName` has 260 UTF-16 units).
const MAX_WIRE_NAME_LEN: usize = 259;

/// Seconds between 1601-01-01 (the Windows epoch) and 1970-01-01.
pub(super) const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;

/// A local file or directory offered to the remote, with the descriptor sent for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalFileEntry {
    descriptor: FileDescriptor,
    path: PathBuf,
}

/// The files on the local clipboard, in the order of the file list sent to the remote: the remote addresses
/// files by index.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::session) struct LocalFileSource {
    entries: Vec<LocalFileEntry>,
}

impl LocalFileSource {
    /// Walks the copied paths (directories recursively) into a file list.
    pub(super) fn build(roots: &[PathBuf]) -> Self {
        let mut entries = Vec::new();
        for root in roots {
            let Some(name) = root.file_name().and_then(|name| name.to_str()) else {
                tracing::debug!(path = %root.display(), "skipping a clipboard path without a usable file name");
                continue;
            };
            collect_entry(root, name, None, &mut entries);
        }
        Self { entries }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The descriptors to send with `Cliprdr::initiate_file_copy`; none of them is dropped there.
    pub(super) fn descriptors(&self) -> Vec<FileDescriptor> {
        self.entries
            .iter()
            .map(|entry| entry.descriptor.clone())
            .collect()
    }

    /// The list for a remote that did not negotiate huge file support (limit: `u32::MAX` bytes): `self`
    /// when no file is bigger, else a new list without them, so the indices match what is sent.
    pub(super) fn without_huge_files(self: Arc<Self>) -> Arc<Self> {
        if !self.entries.iter().any(is_huge) {
            return self;
        }
        let entries = self
            .entries
            .iter()
            .filter(|entry| !is_huge(entry))
            .cloned()
            .collect();
        Arc::new(Self { entries })
    }

    /// Answers a request from the disk. Blocks on I/O.
    pub(super) fn file_contents(
        &self,
        request: &FileContentsRequest,
    ) -> FileContentsResponse<'static> {
        match usize::try_from(request.index)
            .ok()
            .and_then(|index| self.entries.get(index))
        {
            Some(entry) => read_file_contents(request, entry),
            None => FileContentsResponse::new_error(request.stream_id),
        }
    }
}

fn is_huge(entry: &LocalFileEntry) -> bool {
    entry
        .descriptor
        .file_size
        .is_some_and(|size| u32::try_from(size).is_err())
}

/// The local paths of a `text/uri-list`, or `None` unless every entry is a `file://` URI of this computer and
/// there is at least one.
///
/// Comments (`#`) and blank lines are skipped, CRLF is accepted, and the host may be empty or `localhost`.
pub(super) fn parse_uri_list(data: &[u8]) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in data.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        paths.push(file_uri_path(line)?);
    }
    (!paths.is_empty()).then_some(paths)
}

fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_at_checked(5)?;
    if !scheme.eq_ignore_ascii_case(b"file:") {
        return None;
    }
    let path = match rest.strip_prefix(b"//") {
        Some(authority_and_path) => {
            let slash = authority_and_path.iter().position(|&byte| byte == b'/')?;
            let (host, path) = authority_and_path.split_at(slash);
            if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
                return None;
            }
            path
        }
        None => rest,
    };
    let decoded = percent_decode(path)?;
    decoded
        .starts_with(b"/")
        .then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&decoded)))
}

fn percent_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(input.len());
    let mut bytes = input.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = hex_value(bytes.next()?)?;
            let low = hex_value(bytes.next()?)?;
            output.push(high << 4 | low);
        } else {
            output.push(byte);
        }
    }
    Some(output)
}

fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Adds `path` and, for a directory, its contents: directories come before what they hold, children are
/// sorted by name and named relative to the copied item (`dir\sub\file.txt`). What the remote cannot receive is
/// left out, and so are symlinks to directories below the top level, which could loop.
fn collect_entry(
    path: &Path,
    name: &str,
    relative_path: Option<&str>,
    entries: &mut Vec<LocalFileEntry>,
) {
    if MAX_FILE_COUNT <= entries.len() {
        tracing::debug!(path = %path.display(), "the clipboard file list is full; skipping");
        return;
    }
    if name.contains('\\') {
        tracing::debug!(path = %path.display(), "skipping a clipboard file with a backslash in its name");
        return;
    }
    // Follows a symlink: copying a link to a file offers the file.
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "skipping an unreadable clipboard file");
            return;
        }
    };

    let mut descriptor = FileDescriptor::new(name).with_attributes(file_attributes(
        name,
        metadata.is_dir(),
        metadata.permissions().mode(),
    ));
    if let Some(time) = metadata.modified().ok().and_then(windows_file_time) {
        descriptor = descriptor.with_last_write_time(time);
    }
    if let Some(relative_path) = relative_path {
        descriptor = descriptor.with_relative_path(relative_path);
    }
    if !metadata.is_dir() {
        descriptor = descriptor.with_file_size(metadata.len());
    }
    if !is_sendable_descriptor(&descriptor) {
        // Children would have longer names still.
        tracing::debug!(path = %path.display(), "skipping a clipboard file whose name cannot be sent");
        return;
    }
    entries.push(LocalFileEntry {
        descriptor,
        path: path.to_path_buf(),
    });
    if !metadata.is_dir() {
        return;
    }

    let children_path = match relative_path {
        Some(relative_path) => format!("{relative_path}\\{name}"),
        None => name.to_owned(),
    };
    let mut children = match fs::read_dir(path) {
        Ok(read_dir) => read_dir.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "cannot list a clipboard directory");
            return;
        }
    };
    children.sort_by_key(fs::DirEntry::file_name);
    for child in children {
        let child_path = child.path();
        let is_linked_directory = child.file_type().is_ok_and(|kind| kind.is_symlink())
            && fs::metadata(&child_path).is_ok_and(|metadata| metadata.is_dir());
        if is_linked_directory {
            tracing::debug!(path = %child_path.display(), "skipping a linked directory in the clipboard file list");
            continue;
        }
        let child_name = child.file_name();
        let Some(child_name) = child_name.to_str() else {
            tracing::debug!(path = %child_path.display(), "skipping a clipboard file whose name is not UTF-8");
            continue;
        };
        collect_entry(&child_path, child_name, Some(&children_path), entries);
    }
}

fn file_attributes(name: &str, directory: bool, mode: u32) -> ClipboardFileAttributes {
    let mut attributes = ClipboardFileAttributes::empty();
    if directory {
        attributes |= ClipboardFileAttributes::DIRECTORY;
    }
    if mode & 0o200 == 0 {
        attributes |= ClipboardFileAttributes::READONLY;
    }
    if name.starts_with('.') {
        attributes |= ClipboardFileAttributes::HIDDEN;
    }
    if attributes.is_empty() {
        ClipboardFileAttributes::NORMAL
    } else {
        attributes
    }
}

/// A Windows FILETIME: 100 ns ticks since 1601-01-01.
fn windows_file_time(time: SystemTime) -> Option<u64> {
    let since_unix = time.duration_since(UNIX_EPOCH).ok()?;
    let ticks = since_unix
        .as_secs()
        .checked_add(WINDOWS_TO_UNIX_EPOCH_SECS)?
        .checked_mul(10_000_000)?;
    ticks.checked_add(u64::from(since_unix.subsec_nanos() / 100))
}

/// A Windows FILETIME as a time; the Unix epoch for earlier times.
pub(super) fn system_time_from_filetime(ticks: u64) -> SystemTime {
    let seconds = ticks / 10_000_000;
    let nanos = u32::try_from(ticks % 10_000_000).unwrap_or(0) * 100;
    match seconds.checked_sub(WINDOWS_TO_UNIX_EPOCH_SECS) {
        Some(unix) => UNIX_EPOCH + Duration::new(unix, nanos),
        None => UNIX_EPOCH,
    }
}

/// Whether `Cliprdr::initiate_file_copy` keeps `descriptor`. It drops empty names, wire names over 259
/// characters and absolute names, and a dropped entry shifts the index of every later one, so lists are
/// filtered here first. The length counts UTF-16 units as well as characters, which is stricter than Cliprdr.
fn is_sendable_descriptor(descriptor: &FileDescriptor) -> bool {
    if descriptor.name.is_empty() {
        return false;
    }
    let (first_component, wire_chars, wire_units) = match descriptor.relative_path.as_deref() {
        Some(path) if !path.is_empty() => (
            path,
            path.chars().count() + 1 + descriptor.name.chars().count(),
            path.encode_utf16().count() + 1 + descriptor.name.encode_utf16().count(),
        ),
        _ => (
            descriptor.name.as_str(),
            descriptor.name.chars().count(),
            descriptor.name.encode_utf16().count(),
        ),
    };
    wire_chars <= MAX_WIRE_NAME_LEN
        && wire_units <= MAX_WIRE_NAME_LEN
        && !is_absolute_wire_name(first_component)
}

fn is_absolute_wire_name(name: &str) -> bool {
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some('/' | '\\'), _) => true,
        (Some(drive), Some(':')) => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

pub(super) fn is_directory(descriptor: &FileDescriptor) -> bool {
    descriptor
        .attributes
        .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY))
}

/// Answers a `FileContentsRequest` for `entry` from the file on disk. `RANGE` reads return up to
/// [`MAX_FILE_CONTENTS_CHUNK`] bytes, fewer at the end of the file.
fn read_file_contents(
    request: &FileContentsRequest,
    entry: &LocalFileEntry,
) -> FileContentsResponse<'static> {
    if is_directory(&entry.descriptor) {
        tracing::debug!(
            index = request.index,
            "file contents requested for a directory"
        );
        return FileContentsResponse::new_error(request.stream_id);
    }
    if request.flags.contains(FileContentsFlags::SIZE) {
        return match fs::metadata(&entry.path) {
            Ok(metadata) => {
                FileContentsResponse::new_size_response(request.stream_id, metadata.len())
            }
            Err(error) => {
                tracing::debug!(%error, index = request.index, "cannot read a clipboard file size");
                FileContentsResponse::new_error(request.stream_id)
            }
        };
    }

    let read_len = request.requested_size.min(MAX_FILE_CONTENTS_CHUNK);
    let result = fs::File::open(&entry.path).and_then(|file| {
        let mut data = vec![0; read_len as usize];
        let mut filled = 0;
        while filled < data.len() {
            match file.read_at(
                &mut data[filled..],
                request.position.saturating_add(filled as u64),
            ) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        data.truncate(filled);
        Ok(data)
    });
    match result {
        Ok(data) => FileContentsResponse::new_data_response(request.stream_id, data),
        Err(error) => {
            tracing::debug!(%error, index = request.index, position = request.position, "cannot read a clipboard file");
            FileContentsResponse::new_error(request.stream_id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn names(source: &LocalFileSource) -> Vec<String> {
        source
            .entries
            .iter()
            .map(|entry| match entry.descriptor.relative_path.as_deref() {
                Some(path) => format!("{path}\\{}", entry.descriptor.name),
                None => entry.descriptor.name.clone(),
            })
            .collect()
    }

    fn request(
        index: i32,
        flags: FileContentsFlags,
        position: u64,
        size: u32,
    ) -> FileContentsRequest {
        FileContentsRequest {
            stream_id: 7,
            index,
            flags,
            position,
            requested_size: size,
            data_id: None,
        }
    }

    fn entry(path: &Path, directory: bool) -> LocalFileEntry {
        let descriptor = FileDescriptor::new("f").with_attributes(if directory {
            ClipboardFileAttributes::DIRECTORY
        } else {
            ClipboardFileAttributes::NORMAL
        });
        LocalFileEntry {
            descriptor,
            path: path.to_path_buf(),
        }
    }

    #[test]
    fn uri_list_decodes_file_uris() {
        let list = b"# comment\r\nfile:///home/u/a%20b.txt\r\n\r\nfile://localhost/tmp/%C3%A9\nfile://LOCALHOST/x\n";
        let paths = parse_uri_list(list).unwrap();
        assert_eq!(
            paths,
            [
                PathBuf::from("/home/u/a b.txt"),
                PathBuf::from("/tmp/\u{e9}"),
                PathBuf::from("/x"),
            ]
        );
    }

    #[test]
    fn uri_list_rejects_what_is_not_local_files() {
        assert_eq!(parse_uri_list(b""), None);
        assert_eq!(parse_uri_list(b"# only a comment\r\n"), None);
        assert_eq!(parse_uri_list(b"https://example.com/\r\n"), None);
        assert_eq!(
            parse_uri_list(b"file:///a\r\nhttps://example.com/\r\n"),
            None
        );
        assert_eq!(parse_uri_list(b"file://server/share/a\r\n"), None);
        assert_eq!(parse_uri_list(b"file:///bad%zz\r\n"), None);
        assert_eq!(parse_uri_list(b"file:///bad%2\r\n"), None);
        assert_eq!(parse_uri_list(b"file://host\r\n"), None);
    }

    #[test]
    fn walk_orders_directories_before_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("top");
        fs::create_dir_all(root.join("b/inner")).unwrap();
        fs::write(root.join("b/inner/z.txt"), b"z").unwrap();
        fs::write(root.join("b/y.txt"), b"yy").unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        let single = dir.path().join("single.txt");
        fs::write(&single, b"123").unwrap();

        let source = LocalFileSource::build(&[root, single]);
        assert_eq!(
            names(&source),
            [
                "top",
                "top\\a.txt",
                "top\\b",
                "top\\b\\inner",
                "top\\b\\inner\\z.txt",
                "top\\b\\y.txt",
                "single.txt",
            ]
        );
        let sizes: Vec<_> = source
            .entries
            .iter()
            .map(|entry| entry.descriptor.file_size)
            .collect();
        assert_eq!(
            sizes,
            [None, Some(1), None, None, Some(1), Some(2), Some(3)]
        );
        assert_eq!(source.descriptors().len(), 7);
    }

    #[test]
    fn walk_follows_top_level_links_and_skips_linked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("top");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("x"), b"x").unwrap();
        fs::write(root.join("file"), b"f").unwrap();
        symlink(&outside, root.join("dirlink")).unwrap();
        symlink(root.join("file"), root.join("filelink")).unwrap();
        let top_link = dir.path().join("toplink");
        symlink(&outside, &top_link).unwrap();

        assert_eq!(
            names(&LocalFileSource::build(&[root])),
            ["top", "top\\file", "top\\filelink"]
        );
        assert_eq!(
            names(&LocalFileSource::build(&[top_link])),
            ["toplink", "toplink\\x"]
        );
    }

    #[test]
    fn walk_skips_names_the_remote_cannot_take() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("top");
        let long_dir = "d".repeat(200);
        fs::create_dir_all(root.join(&long_dir)).unwrap();
        fs::write(root.join(&long_dir).join("f".repeat(100)), b"x").unwrap();
        fs::write(root.join("back\\slash"), b"x").unwrap();
        fs::write(root.join("ok"), b"x").unwrap();
        // Two UTF-16 units per character: the wire name of `c` is 141 characters but 276 units.
        let wide = |letter: char| format!("{letter}{}", "\u{1F600}".repeat(44));
        let (a, b, c) = (wide('a'), wide('b'), wide('c'));
        fs::create_dir_all(root.join(&a).join(&b)).unwrap();
        fs::write(root.join(&a).join(&b).join(&c), b"x").unwrap();

        let source = LocalFileSource::build(&[root]);
        assert_eq!(
            names(&source),
            [
                "top".to_owned(),
                format!("top\\{a}"),
                format!("top\\{a}\\{b}"),
                format!("top\\{long_dir}"),
                "top\\ok".to_owned(),
            ]
        );
    }

    #[test]
    fn descriptor_attributes_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("top");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("plain"), b"p").unwrap();
        fs::write(root.join(".hidden"), b"h").unwrap();
        let locked = root.join("locked");
        fs::write(&locked, b"l").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();

        let source = LocalFileSource::build(&[root]);
        let attributes: Vec<_> = source
            .entries
            .iter()
            .map(|entry| entry.descriptor.attributes.unwrap())
            .collect();
        assert_eq!(
            attributes,
            [
                ClipboardFileAttributes::DIRECTORY,
                ClipboardFileAttributes::HIDDEN,
                ClipboardFileAttributes::READONLY,
                ClipboardFileAttributes::NORMAL,
            ]
        );
        // Sorted by name: ".hidden", "locked", "plain".
        let time = source.entries[1].descriptor.last_write_time.unwrap();
        assert!(time > WINDOWS_TO_UNIX_EPOCH_SECS * 10_000_000);
    }

    #[test]
    fn huge_files_are_filtered() {
        let mut source = LocalFileSource::default();
        for (name, size) in [
            ("small", 5u64),
            ("huge", u64::from(u32::MAX) + 1),
            ("edge", u64::from(u32::MAX)),
        ] {
            source.entries.push(LocalFileEntry {
                descriptor: FileDescriptor::new(name).with_file_size(size),
                path: PathBuf::from(name),
            });
        }
        source.entries.push(entry(Path::new("dir"), true));
        let filtered = Arc::new(source).without_huge_files();
        let kept: Vec<_> = filtered
            .entries
            .iter()
            .map(|entry| entry.descriptor.name.as_str())
            .collect();
        assert_eq!(kept, ["small", "edge", "f"]);
        // Without huge files the list is not copied.
        assert!(Arc::ptr_eq(
            &filtered.clone().without_huge_files(),
            &filtered
        ));
    }

    #[test]
    fn filetimes_convert() {
        assert_eq!(system_time_from_filetime(0), UNIX_EPOCH);
        assert_eq!(
            system_time_from_filetime((WINDOWS_TO_UNIX_EPOCH_SECS * 10_000_000) + 15),
            UNIX_EPOCH + Duration::from_nanos(1500)
        );
        let now = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_700);
        assert_eq!(
            system_time_from_filetime(windows_file_time(now).unwrap()),
            now
        );
    }

    #[test]
    fn size_and_range_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        fs::write(&path, b"0123456789").unwrap();
        let source = LocalFileSource {
            entries: vec![entry(&path, false), entry(dir.path(), true)],
        };

        let response = source.file_contents(&request(0, FileContentsFlags::SIZE, 0, 8));
        assert_eq!(response, FileContentsResponse::new_size_response(7, 10));

        let response = source.file_contents(&request(0, FileContentsFlags::RANGE, 3, 4));
        assert_eq!(
            response,
            FileContentsResponse::new_data_response(7, b"3456".to_vec())
        );

        // Past the end: a short read.
        let response = source.file_contents(&request(0, FileContentsFlags::RANGE, 8, 100));
        assert_eq!(
            response,
            FileContentsResponse::new_data_response(7, b"89".to_vec())
        );
        let response = source.file_contents(&request(0, FileContentsFlags::RANGE, 50, 100));
        assert_eq!(
            response,
            FileContentsResponse::new_data_response(7, Vec::new())
        );

        // A directory, an unknown index and a vanished file are errors.
        for index in [1, 2, -1] {
            let response = source.file_contents(&request(index, FileContentsFlags::RANGE, 0, 1));
            assert_eq!(response, FileContentsResponse::new_error(7));
        }
        fs::remove_file(&path).unwrap();
        let response = source.file_contents(&request(0, FileContentsFlags::RANGE, 0, 1));
        assert_eq!(response, FileContentsResponse::new_error(7));
    }

    #[test]
    fn range_reads_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big");
        fs::write(&path, vec![1u8; MAX_FILE_CONTENTS_CHUNK as usize + 10]).unwrap();
        let source = LocalFileSource {
            entries: vec![entry(&path, false)],
        };
        let response = source.file_contents(&request(0, FileContentsFlags::RANGE, 0, u32::MAX));
        let expected =
            FileContentsResponse::new_data_response(7, vec![1u8; MAX_FILE_CONTENTS_CHUNK as usize]);
        assert_eq!(response, expected);
    }
}
