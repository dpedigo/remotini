//! Files copied on the remote computer: the tree the FUSE mount shows and the cache of the contents read
//! from the remote. Nothing here depends on FUSE; `remote_fs.rs` is the thin layer on top.
//!
//! # Tree
//!
//! Each file list the remote publishes becomes a *generation*: a directory named by its number under the
//! root, holding the copied items. The last [`MAX_GENERATIONS`] generations are kept; an older one
//! disappears together with its cached chunks. Inode numbers are `generation << 32 | node`, so they are unique
//! across generations, and the root is inode 1.
//!
//! A tree is built from the descriptors: `relative_path` (separated by `\`) plus `name`. Missing intermediate
//! directories are created, a duplicate path keeps its first entry, and a name that cannot be a path
//! component on this computer (empty, `.`, `..`, containing `/`, `\` or NUL) drops its entry, as does a file
//! over `i64::MAX` bytes. A file keeps the position of its descriptor, which is the index the remote's
//! requests use.
//!
//! # Reads
//!
//! The contents are fetched in [`CHUNK`]-sized aligned ranges, each with one `FileContentsRequest` queued as
//! [`Outgoing::RequestFileContents`] for the session thread. A read computes the chunks it needs (at most two
//! for a FUSE read) and waits for them through a [`Reply`] closure; several reads of one pending chunk share
//! its request. When a read needs a chunk, the chunk after the read is requested too. Ready chunks are kept
//! up to [`CACHE_LIMIT`] bytes, least recently used first out.
//!
//! The answer of a chunk arrives through [`RemoteFiles::handle_response`], which `FilesBackend` calls for each
//! `FileContentsResponse`: `Cliprdr` reports every failure and timeout through that callback, so a stream
//! is retired exactly there. A short answer is stored as it is, and a read that needs bytes beyond it gets what
//! is there.
//!
//! # Connections
//!
//! A generation belongs to the connection that published it, because its lock and file indices only mean
//! something to that connection's remote. After a reconnect ([`RemoteFiles::connection_started`]) its pending
//! chunks fail and every read of it answers an I/O error. [`RemoteFiles::shutdown`] fails everything pending, so
//! no read hangs when the mount goes away.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp::cliprdr::pdu::{
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
};
use tokio::sync::mpsc::UnboundedSender;

use super::Outgoing;
use super::files::{is_directory, system_time_from_filetime};
use crate::sync::LockExt as _;

/// The unit of fetching from the remote. Chunks are aligned to it.
const CHUNK: u64 = 1024 * 1024;

/// Generations kept; the oldest goes when another is published.
const MAX_GENERATIONS: usize = 4;

/// Bytes of ready chunks kept.
const CACHE_LIMIT: usize = 32 * 1024 * 1024;

/// The largest file shown: file sizes are signed in the kernel, and chunk positions stay below `u64::MAX`.
const MAX_FILE_SIZE: u64 = i64::MAX as u64;

/// The inode of the mount's root.
pub(super) const ROOT: u64 = 1;

/// Why a read failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadError {
    /// The remote did not deliver, the connection ended, or the mount is shutting down.
    Io,
    /// No such file, or its generation is gone.
    NotFound,
    IsDirectory,
}

/// Completes one read; called once, on whichever thread finishes it, never with the cache locked.
pub(super) type Reply = Box<dyn FnOnce(Result<Vec<u8>, ReadError>) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
}

/// What `getattr` and `lookup` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Attr {
    pub(super) ino: u64,
    pub(super) kind: Kind,
    pub(super) size: u64,
    pub(super) mtime: SystemTime,
}

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirEntry {
    pub(super) ino: u64,
    pub(super) kind: Kind,
    pub(super) name: String,
}

/// A generation just published: what the local clipboard offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Published {
    pub(super) number: u64,
    /// The names of the copied items (the top level of the generation's directory).
    pub(super) items: Vec<String>,
}

#[derive(Debug)]
enum NodeKind {
    Directory { children: Vec<u32> },
    File { index: i32, size: u64 },
}

impl NodeKind {
    fn empty_directory() -> Self {
        Self::Directory {
            children: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct Node {
    name: String,
    kind: NodeKind,
    mtime: SystemTime,
}

/// The tree of one file list. Node 0 is the generation's directory.
#[derive(Debug)]
struct Generation {
    number: u64,
    connection: u64,
    clip_data_id: Option<u32>,
    nodes: Vec<Node>,
    by_name: HashMap<(u32, String), u32>,
}

impl Generation {
    fn build(
        number: u64,
        connection: u64,
        clip_data_id: Option<u32>,
        files: &[FileDescriptor],
    ) -> Self {
        let mut generation = Self {
            number,
            connection,
            clip_data_id,
            nodes: vec![Node {
                name: number.to_string(),
                kind: NodeKind::empty_directory(),
                mtime: SystemTime::now(),
            }],
            by_name: HashMap::new(),
        };
        for (position, file) in files.iter().enumerate() {
            let Ok(index) = i32::try_from(position) else {
                break;
            };
            generation.add_descriptor(index, file);
        }
        generation
    }

    fn add_descriptor(&mut self, index: i32, file: &FileDescriptor) {
        let mut components: Vec<&str> = file
            .relative_path
            .as_deref()
            .unwrap_or_default()
            .split('\\')
            .filter(|component| !component.is_empty())
            .collect();
        components.push(&file.name);
        if !components.iter().all(|component| is_valid_name(component)) {
            tracing::debug!(name = %file.name, "skipping a remote file with an unusable name");
            return;
        }
        let Some((last, parents)) = components.split_last() else {
            return;
        };
        let mut parent = 0;
        for component in parents {
            parent = match self.by_name.get(&(parent, (*component).to_owned())) {
                Some(&child)
                    if matches!(self.nodes[child as usize].kind, NodeKind::Directory { .. }) =>
                {
                    child
                }
                Some(_) => {
                    tracing::debug!(name = %file.name, "skipping a remote file below a file");
                    return;
                }
                None => {
                    let Some(child) =
                        self.add_node(parent, component, NodeKind::empty_directory(), UNIX_EPOCH)
                    else {
                        return;
                    };
                    child
                }
            };
        }
        if self.by_name.contains_key(&(parent, (*last).to_owned())) {
            tracing::debug!(name = %file.name, "skipping a duplicate remote file");
            return;
        }
        let kind = if is_directory(file) {
            NodeKind::empty_directory()
        } else {
            let size = file.file_size.unwrap_or_else(|| {
                tracing::debug!(name = %file.name, "remote file without a size");
                0
            });
            if MAX_FILE_SIZE < size {
                tracing::debug!(name = %file.name, size, "skipping a remote file too big to show");
                return;
            }
            NodeKind::File { index, size }
        };
        let mtime = file
            .last_write_time
            .map_or(UNIX_EPOCH, system_time_from_filetime);
        self.add_node(parent, last, kind, mtime);
    }

    fn add_node(
        &mut self,
        parent: u32,
        name: &str,
        kind: NodeKind,
        mtime: SystemTime,
    ) -> Option<u32> {
        let id = u32::try_from(self.nodes.len()).ok()?;
        self.nodes.push(Node {
            name: name.to_owned(),
            kind,
            mtime,
        });
        self.by_name.insert((parent, name.to_owned()), id);
        if let Some(Node {
            kind: NodeKind::Directory { children },
            ..
        }) = self.nodes.get_mut(parent as usize)
        {
            children.push(id);
        }
        Some(id)
    }

    fn ino(&self, node: u32) -> u64 {
        (self.number << 32) | u64::from(node)
    }

    fn attr(&self, node: u32) -> Option<Attr> {
        let entry = self.nodes.get(node as usize)?;
        let (kind, size) = match entry.kind {
            NodeKind::Directory { .. } => (Kind::Directory, 0),
            NodeKind::File { size, .. } => (Kind::File, size),
        };
        Some(Attr {
            ino: self.ino(node),
            kind,
            size,
            mtime: entry.mtime,
        })
    }

    fn children(&self, node: u32) -> &[u32] {
        match self.nodes.get(node as usize).map(|entry| &entry.kind) {
            Some(NodeKind::Directory { children }) => children,
            _ => &[],
        }
    }

    fn items(&self) -> Vec<String> {
        self.children(0)
            .iter()
            .map(|&child| self.nodes[child as usize].name.clone())
            .collect()
    }
}

/// Whether `name` can be one path component of a file on this computer.
fn is_valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0'])
}

/// The chunks a read of `len` bytes at `offset` in a file of `size` bytes needs, and where it ends: `None`
/// when it asks for nothing (at or past the end, or empty).
fn read_span(offset: u64, len: u32, size: u64) -> Option<ReadSpan> {
    let end = offset.saturating_add(u64::from(len)).min(size);
    (len > 0 && offset < end).then(|| ReadSpan {
        first: offset / CHUNK,
        last: (end - 1) / CHUNK,
        end,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadSpan {
    first: u64,
    last: u64,
    /// The end of the bytes to read (exclusive).
    end: u64,
}

/// The size to request for `chunk` of a file of `size` bytes.
fn chunk_request_size(size: u64, chunk: u64) -> u32 {
    let remaining = size.saturating_sub(chunk * CHUNK);
    u32::try_from(remaining.min(CHUNK)).unwrap_or(u32::MAX)
}

/// The bytes `offset..end` out of the chunks of a read, in any order. Stops at the first chunk that came up
/// short, so what is returned is contiguous.
fn assemble(offset: u64, end: u64, parts: &mut [(u64, Arc<Vec<u8>>)]) -> Vec<u8> {
    parts.sort_by_key(|(chunk, _)| *chunk);
    let mut out = Vec::with_capacity(usize::try_from(end - offset).unwrap_or(0));
    for (chunk, data) in &*parts {
        let start = chunk * CHUNK;
        let low = usize::try_from(offset.max(start) - start).unwrap_or(usize::MAX);
        let high = usize::try_from(end.min(start + CHUNK) - start).unwrap_or(usize::MAX);
        let slice = data
            .get(low.min(data.len())..high.min(data.len()))
            .unwrap_or_default();
        out.extend_from_slice(slice);
        if slice.len() < high - low {
            break;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChunkKey {
    generation: u64,
    index: i32,
    chunk: u64,
}

#[derive(Debug)]
enum Chunk {
    Pending {
        stream_id: u32,
        connection: u64,
        /// The reads waiting for this chunk.
        waiters: Vec<u64>,
    },
    Ready {
        data: Arc<Vec<u8>>,
        last_used: u64,
    },
}

struct PendingRead {
    data: Parts,
    /// Chunks not delivered yet.
    missing: usize,
    reply: Reply,
}

/// The chunks of a read, put together into its bytes only after the lock is released.
struct Parts {
    offset: u64,
    end: u64,
    chunks: Vec<(u64, Arc<Vec<u8>>)>,
}

impl Parts {
    /// A read of nothing.
    fn empty(offset: u64) -> Self {
        Self {
            offset,
            end: offset,
            chunks: Vec::new(),
        }
    }

    fn assemble(mut self) -> Vec<u8> {
        assemble(self.offset, self.end, &mut self.chunks)
    }
}

/// Where a chunk stands for a read.
enum Want {
    Ready(Arc<Vec<u8>>),
    Waiting,
    Failed,
}

/// What a file's read needs to know.
#[derive(Debug, Clone, Copy)]
struct Target {
    generation: u64,
    index: i32,
    size: u64,
    connection: u64,
    clip_data_id: Option<u32>,
}

/// Reads that finished under the lock, answered by [`RemoteFiles::with_state`] once it is released.
type Done = Vec<(Reply, Result<Parts, ReadError>)>;

struct State {
    generations: VecDeque<Generation>,
    last_generation: u64,
    /// The connection whose files can be read.
    connection: u64,
    closed: bool,
    chunks: HashMap<ChunkKey, Chunk>,
    /// The chunk each outstanding stream id fetches.
    streams: HashMap<u32, ChunkKey>,
    reads: HashMap<u64, PendingRead>,
    last_read: u64,
    last_stream: u32,
    cached_bytes: usize,
    clock: u64,
}

/// The remote's files, shared by the session thread (which publishes lists and delivers answers) and the
/// FUSE thread (which reads).
pub(super) struct RemoteFiles {
    state: Mutex<State>,
    queue: UnboundedSender<Outgoing>,
}

impl std::fmt::Debug for RemoteFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteFiles").finish_non_exhaustive()
    }
}

impl RemoteFiles {
    pub(super) fn new(queue: UnboundedSender<Outgoing>) -> Self {
        Self {
            state: Mutex::new(State {
                generations: VecDeque::new(),
                last_generation: 0,
                connection: 0,
                closed: false,
                chunks: HashMap::new(),
                streams: HashMap::new(),
                reads: HashMap::new(),
                last_read: 0,
                last_stream: 0,
                cached_bytes: 0,
                clock: 0,
            }),
            queue,
        }
    }

    /// Adds the files of a Format List as a new generation of `connection`.
    pub(super) fn publish(
        &self,
        connection: u64,
        files: &[FileDescriptor],
        clip_data_id: Option<u32>,
    ) -> Published {
        let number = self.with_state(|state, _| {
            state.last_generation += 1;
            state.last_generation
        });
        // Built without the lock: a long list must not hold up the reads of the mount.
        let generation = Generation::build(number, connection, clip_data_id, files);
        let published = Published {
            number,
            items: generation.items(),
        };
        self.with_state(|state, done| {
            state.generations.push_back(generation);
            while state.generations.len() > MAX_GENERATIONS {
                if let Some(old) = state.generations.pop_front() {
                    state.forget_generation(old.number, done);
                }
            }
        });
        published
    }

    /// A new connection's backend exists: the pending reads of earlier connections fail.
    pub(super) fn connection_started(&self, connection: u64) {
        self.with_state(|state, done| {
            state.connection = connection;
            let stale: Vec<u32> = state
                .chunks
                .values()
                .filter_map(|chunk| match chunk {
                    Chunk::Pending {
                        stream_id,
                        connection: owner,
                        ..
                    } if *owner != connection => Some(*stream_id),
                    _ => None,
                })
                .collect();
            for stream_id in stale {
                state.retire(stream_id, None, done);
            }
        });
    }

    /// Fails everything pending and refuses further reads.
    pub(super) fn shutdown(&self) {
        self.with_state(|state, done| {
            state.closed = true;
            let streams: Vec<u32> = state.streams.keys().copied().collect();
            for stream_id in streams {
                state.retire(stream_id, None, done);
            }
        });
    }

    /// Takes the answer to a request of this cache; `false` if the stream is not one of its own.
    pub(super) fn handle_response(&self, response: &FileContentsResponse<'_>) -> bool {
        // Copied before locking: the copy is up to a chunk, and the FUSE thread waits for the lock.
        let data = (!response.is_error()).then(|| {
            let data = response.data();
            data[..data.len().min(CHUNK as usize)].to_vec()
        });
        self.with_state(|state, done| state.retire(response.stream_id(), data, done))
    }

    /// Fails a request that was never sent.
    pub(super) fn fail_stream(&self, stream_id: u32) {
        self.with_state(|state, done| {
            state.retire(stream_id, None, done);
        });
    }

    pub(super) fn getattr(&self, ino: u64) -> Option<Attr> {
        let state = self.state.locked();
        if ino == ROOT {
            return Some(root_attr());
        }
        let (generation, node) = state.node(ino)?;
        generation.attr(node)
    }

    pub(super) fn lookup(&self, parent: u64, name: &str) -> Option<Attr> {
        let state = self.state.locked();
        if parent == ROOT {
            // Only the name readdir lists: `parse` would also take "+3" and "03".
            if name.starts_with(['0', '+']) {
                return None;
            }
            let number = name.parse::<u64>().ok()?;
            let generation = state
                .generations
                .iter()
                .find(|generation| generation.number == number)?;
            return generation.attr(0);
        }
        let (generation, node) = state.node(parent)?;
        let child = generation.by_name.get(&(node, name.to_owned()))?;
        generation.attr(*child)
    }

    /// Up to `max` entries of a directory from the `from`-th on; `None` if `ino` is no directory.
    pub(super) fn readdir(&self, ino: u64, from: usize, max: usize) -> Option<Vec<DirEntry>> {
        let state = self.state.locked();
        if ino == ROOT {
            return Some(
                state
                    .generations
                    .iter()
                    .skip(from)
                    .take(max)
                    .map(|generation| DirEntry {
                        ino: generation.ino(0),
                        kind: Kind::Directory,
                        name: generation.number.to_string(),
                    })
                    .collect(),
            );
        }
        let (generation, node) = state.node(ino)?;
        let attr = generation.attr(node)?;
        if attr.kind != Kind::Directory {
            return None;
        }
        Some(
            generation
                .children(node)
                .iter()
                .skip(from)
                .take(max)
                .filter_map(|&child| {
                    let attr = generation.attr(child)?;
                    Some(DirEntry {
                        ino: attr.ino,
                        kind: attr.kind,
                        name: generation.nodes[child as usize].name.clone(),
                    })
                })
                .collect(),
        )
    }

    /// Reads `len` bytes at `offset` of the file `ino`; `reply` gets them, fewer at the end of the file.
    pub(super) fn read(&self, ino: u64, offset: u64, len: u32, reply: Reply) {
        self.with_state(|state, done| state.read(&self.queue, ino, offset, len, reply, done));
    }

    /// Runs `change` under the lock, then answers the reads it finished: a reply never runs with the lock held.
    fn with_state<R>(&self, change: impl FnOnce(&mut State, &mut Done) -> R) -> R {
        let mut done = Done::new();
        let result = change(&mut self.state.locked(), &mut done);
        for (reply, parts) in done {
            reply(parts.map(Parts::assemble));
        }
        result
    }
}

fn root_attr() -> Attr {
    Attr {
        ino: ROOT,
        kind: Kind::Directory,
        size: 0,
        mtime: UNIX_EPOCH,
    }
}

impl State {
    /// The generation and node an inode names.
    fn node(&self, ino: u64) -> Option<(&Generation, u32)> {
        let number = ino >> 32;
        let node = u32::try_from(ino & 0xFFFF_FFFF).ok()?;
        let generation = self
            .generations
            .iter()
            .find(|generation| generation.number == number)?;
        ((node as usize) < generation.nodes.len()).then_some((generation, node))
    }

    fn target(&self, ino: u64) -> Result<Target, ReadError> {
        if self.closed {
            return Err(ReadError::Io);
        }
        let (generation, node) = self.node(ino).ok_or(ReadError::NotFound)?;
        let NodeKind::File { index, size } = generation.nodes[node as usize].kind else {
            return Err(ReadError::IsDirectory);
        };
        if generation.connection != self.connection {
            return Err(ReadError::Io);
        }
        Ok(Target {
            generation: generation.number,
            index,
            size,
            connection: generation.connection,
            clip_data_id: generation.clip_data_id,
        })
    }

    fn read(
        &mut self,
        queue: &UnboundedSender<Outgoing>,
        ino: u64,
        offset: u64,
        len: u32,
        reply: Reply,
        done: &mut Done,
    ) {
        let target = match self.target(ino) {
            Ok(target) => target,
            Err(error) => {
                done.push((reply, Err(error)));
                return;
            }
        };
        let Some(span) = read_span(offset, len, target.size) else {
            done.push((reply, Ok(Parts::empty(offset))));
            return;
        };
        self.last_read += 1;
        let id = self.last_read;
        let mut read = PendingRead {
            data: Parts {
                offset,
                end: span.end,
                chunks: Vec::new(),
            },
            missing: 0,
            reply,
        };
        for chunk in span.first..=span.last {
            match self.want(queue, target, chunk, Some(id)) {
                Want::Ready(data) => read.data.chunks.push((chunk, data)),
                Want::Waiting => read.missing += 1,
                Want::Failed => {
                    // Waiters registered for this read find no read when their chunks arrive.
                    done.push((read.reply, Err(ReadError::Io)));
                    return;
                }
            }
        }
        if (span.last + 1) * CHUNK < target.size {
            self.want(queue, target, span.last + 1, None);
        }
        if read.missing == 0 {
            done.push((read.reply, Ok(read.data)));
        } else {
            self.reads.insert(id, read);
        }
    }

    /// Finds `chunk` in the cache or requests it, registering `waiter` for it.
    fn want(
        &mut self,
        queue: &UnboundedSender<Outgoing>,
        target: Target,
        chunk: u64,
        waiter: Option<u64>,
    ) -> Want {
        let key = ChunkKey {
            generation: target.generation,
            index: target.index,
            chunk,
        };
        self.clock += 1;
        match self.chunks.get_mut(&key) {
            Some(Chunk::Ready { data, last_used }) => {
                *last_used = self.clock;
                return Want::Ready(Arc::clone(data));
            }
            Some(Chunk::Pending { waiters, .. }) => {
                waiters.extend(waiter);
                return Want::Waiting;
            }
            None => {}
        }
        let stream_id = self.fresh_stream_id();
        let request = FileContentsRequest {
            stream_id,
            index: target.index,
            flags: FileContentsFlags::RANGE,
            position: chunk * CHUNK,
            requested_size: chunk_request_size(target.size, chunk),
            data_id: target.clip_data_id,
        };
        let outgoing = Outgoing::RequestFileContents {
            connection: target.connection,
            request,
        };
        if queue.send(outgoing).is_err() {
            return Want::Failed;
        }
        self.streams.insert(stream_id, key);
        self.chunks.insert(
            key,
            Chunk::Pending {
                stream_id,
                connection: target.connection,
                waiters: waiter.into_iter().collect(),
            },
        );
        Want::Waiting
    }

    fn fresh_stream_id(&mut self) -> u32 {
        loop {
            self.last_stream = self.last_stream.wrapping_add(1);
            if self.last_stream != 0 && !self.streams.contains_key(&self.last_stream) {
                return self.last_stream;
            }
        }
    }

    /// Ends a stream with its data, or with a failure when there is none. `false` if the stream is unknown.
    fn retire(&mut self, stream_id: u32, data: Option<Vec<u8>>, done: &mut Done) -> bool {
        let Some(key) = self.streams.remove(&stream_id) else {
            return false;
        };
        let Some(Chunk::Pending { waiters, .. }) = self.chunks.remove(&key) else {
            return true;
        };
        let Some(data) = data else {
            for waiter in waiters {
                self.fail_read(waiter, done);
            }
            return true;
        };
        let data = Arc::new(data);
        for waiter in waiters {
            self.deliver(waiter, key.chunk, &data, done);
        }
        self.clock += 1;
        self.cached_bytes += data.len();
        self.chunks.insert(
            key,
            Chunk::Ready {
                data,
                last_used: self.clock,
            },
        );
        self.evict();
        true
    }

    fn deliver(&mut self, read_id: u64, chunk: u64, data: &Arc<Vec<u8>>, done: &mut Done) {
        let Some(read) = self.reads.get_mut(&read_id) else {
            return;
        };
        read.data.chunks.push((chunk, Arc::clone(data)));
        read.missing -= 1;
        if read.missing == 0
            && let Some(read) = self.reads.remove(&read_id)
        {
            done.push((read.reply, Ok(read.data)));
        }
    }

    fn fail_read(&mut self, read_id: u64, done: &mut Done) {
        if let Some(read) = self.reads.remove(&read_id) {
            done.push((read.reply, Err(ReadError::Io)));
        }
    }

    /// Drops the least recently used ready chunks until the cache fits.
    fn evict(&mut self) {
        while CACHE_LIMIT < self.cached_bytes {
            let oldest = self
                .chunks
                .iter()
                .filter_map(|(key, chunk)| match chunk {
                    Chunk::Ready { last_used, .. } => Some((*last_used, *key)),
                    Chunk::Pending { .. } => None,
                })
                .min_by_key(|(last_used, _)| *last_used);
            let Some((_, key)) = oldest else {
                return;
            };
            if let Some(Chunk::Ready { data, .. }) = self.chunks.remove(&key) {
                self.cached_bytes -= data.len();
            }
        }
    }

    /// Drops a generation's chunks; its pending reads fail.
    fn forget_generation(&mut self, number: u64, done: &mut Done) {
        let keys: Vec<ChunkKey> = self
            .chunks
            .keys()
            .filter(|key| key.generation == number)
            .copied()
            .collect();
        for key in keys {
            match self.chunks.get(&key) {
                Some(Chunk::Pending { stream_id, .. }) => {
                    let stream_id = *stream_id;
                    self.retire(stream_id, None, done);
                }
                Some(Chunk::Ready { data, .. }) => {
                    self.cached_bytes -= data.len();
                    self.chunks.remove(&key);
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ironrdp::cliprdr::pdu::ClipboardFileAttributes;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::super::files::WINDOWS_TO_UNIX_EPOCH_SECS;
    use super::*;

    type Slot = Arc<Mutex<Option<Result<Vec<u8>, ReadError>>>>;

    fn reply_slot() -> (Reply, Slot) {
        let slot: Slot = Arc::new(Mutex::new(None));
        let writer = Arc::clone(&slot);
        let reply: Reply = Box::new(move |result| {
            *writer.lock().unwrap() = Some(result);
        });
        (reply, slot)
    }

    fn result(slot: &Slot) -> Option<Result<Vec<u8>, ReadError>> {
        slot.lock().unwrap().take()
    }

    fn setup() -> (RemoteFiles, UnboundedReceiver<Outgoing>) {
        let (queue, requests) = unbounded_channel();
        let files = RemoteFiles::new(queue);
        files.connection_started(1);
        (files, requests)
    }

    fn file(name: &str, relative_path: Option<&str>, size: Option<u64>) -> FileDescriptor {
        let mut descriptor = FileDescriptor::new(name);
        descriptor.relative_path = relative_path.map(str::to_owned);
        descriptor.file_size = size;
        descriptor
    }

    fn directory(name: &str, relative_path: Option<&str>) -> FileDescriptor {
        file(name, relative_path, None).with_attributes(ClipboardFileAttributes::DIRECTORY)
    }

    /// Publishes one file of `size` bytes as connection 1 and returns its inode.
    fn publish_one(files: &RemoteFiles, size: u64) -> u64 {
        let published = files.publish(1, &[file("f", None, Some(size))], Some(7));
        let directory = files
            .lookup(ROOT, &published.number.to_string())
            .unwrap()
            .ino;
        files.lookup(directory, "f").unwrap().ino
    }

    fn next_request(requests: &mut UnboundedReceiver<Outgoing>) -> Option<FileContentsRequest> {
        match requests.try_recv() {
            Ok(Outgoing::RequestFileContents { request, .. }) => Some(request),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(_) => None,
        }
    }

    fn answer(files: &RemoteFiles, request: &FileContentsRequest, fill: u8) {
        let data = vec![fill; request.requested_size as usize];
        assert!(
            files.handle_response(&FileContentsResponse::new_data_response(
                request.stream_id,
                data
            ))
        );
    }

    /// Answers everything queued, each chunk filled with its number.
    fn answer_all(files: &RemoteFiles, requests: &mut UnboundedReceiver<Outgoing>) {
        while let Some(request) = next_request(requests) {
            answer(files, &request, (request.position / CHUNK) as u8);
        }
    }

    fn names(entries: Vec<DirEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.name).collect()
    }

    #[test]
    fn the_tree_follows_the_descriptors() {
        let (files, mut requests) = setup();
        let mut with_time = file("deep.txt", Some("A\\B"), Some(5));
        with_time.last_write_time = Some((WINDOWS_TO_UNIX_EPOCH_SECS + 1000) * 10_000_000);
        let published = files.publish(
            1,
            &[
                directory("A", None),
                with_time,
                file("deep.txt", Some("A\\B"), Some(9)),
                directory("Empty", None),
                file("top", None, None),
                file("..", None, Some(1)),
                file("a/b", None, Some(1)),
                file("x", Some("A\\B\\deep.txt"), Some(1)),
            ],
            Some(3),
        );
        assert_eq!(published.items, ["A", "Empty", "top"]);

        let generation = files.lookup(ROOT, &published.number.to_string()).unwrap();
        assert_eq!(generation.kind, Kind::Directory);
        let top = files.readdir(generation.ino, 0, 100).unwrap();
        assert_eq!(names(top.clone()), ["A", "Empty", "top"]);
        assert_eq!(top[2].kind, Kind::File);
        assert_eq!(files.getattr(top[2].ino).unwrap().size, 0);

        let a = files.lookup(generation.ino, "A").unwrap();
        let b = files.lookup(a.ino, "B").unwrap();
        assert_eq!(b.kind, Kind::Directory);
        assert_eq!(files.readdir(a.ino, 0, 100).map(names).unwrap(), ["B"]);
        assert!(
            files
                .readdir(files.lookup(generation.ino, "Empty").unwrap().ino, 0, 10)
                .unwrap()
                .is_empty()
        );

        // The first of two duplicates stays, with its time.
        let deep = files.lookup(b.ino, "deep.txt").unwrap();
        assert_eq!((deep.kind, deep.size), (Kind::File, 5));
        assert_eq!(deep.mtime, UNIX_EPOCH + Duration::from_secs(1000));
        assert_eq!(
            files.readdir(b.ino, 0, 10).map(names).unwrap(),
            ["deep.txt"]
        );
        // A file is no directory, and its descriptor index (1) is what a read asks for.
        assert!(files.readdir(deep.ino, 0, 10).is_none());
        let (reply, _slot) = reply_slot();
        files.read(deep.ino, 0, 5, reply);
        assert_eq!(next_request(&mut requests).unwrap().index, 1);
    }

    #[test]
    fn generations_answer_only_to_their_listed_name() {
        let (files, _requests) = setup();
        let published = files.publish(1, &[file("f", None, Some(1))], None);
        assert_eq!(published.number, 1);
        assert!(files.lookup(ROOT, "1").is_some());
        for alias in ["+1", "01", "1 ", ""] {
            assert!(files.lookup(ROOT, alias).is_none(), "{alias:?}");
        }
    }

    #[test]
    fn files_too_big_to_show_are_left_out_and_the_biggest_reads_safely() {
        let (files, mut requests) = setup();
        let published = files.publish(
            1,
            &[
                file("too big", None, Some(MAX_FILE_SIZE + 1)),
                file("biggest", None, Some(MAX_FILE_SIZE)),
                file("endless", None, Some(u64::MAX)),
            ],
            None,
        );
        assert_eq!(published.items, ["biggest"]);
        let directory = files.lookup(ROOT, "1").unwrap().ino;
        let biggest = files.lookup(directory, "biggest").unwrap();
        // The last bytes: the chunk positions do not overflow, and the request keeps its descriptor index.
        let (reply, _slot) = reply_slot();
        files.read(biggest.ino, MAX_FILE_SIZE - 3, 100, reply);
        let request = next_request(&mut requests).unwrap();
        assert_eq!(request.index, 1);
        assert_eq!(request.position, (MAX_FILE_SIZE - 3) / CHUNK * CHUNK);
        assert!(
            next_request(&mut requests).is_none(),
            "nothing to prefetch past the end"
        );
    }

    #[test]
    fn listings_are_paged() {
        let (files, _requests) = setup();
        let descriptors: Vec<_> = (0..5)
            .map(|number| file(&format!("f{number}"), None, Some(1)))
            .collect();
        let published = files.publish(1, &descriptors, None);
        let directory = files
            .lookup(ROOT, &published.number.to_string())
            .unwrap()
            .ino;
        assert_eq!(
            files.readdir(directory, 2, 2).map(names).unwrap(),
            ["f2", "f3"]
        );
        assert!(files.readdir(directory, 5, 2).unwrap().is_empty());
    }

    #[test]
    fn old_generations_go_and_inodes_stay_unique() {
        let (files, _requests) = setup();
        let mut inodes = Vec::new();
        for _ in 0..6 {
            inodes.push(publish_one(&files, 10));
        }
        assert_eq!(
            files.readdir(ROOT, 0, 100).map(names).unwrap(),
            ["3", "4", "5", "6"]
        );
        assert!(files.lookup(ROOT, "2").is_none());
        assert!(files.getattr(inodes[0]).is_none());
        assert!(files.getattr(inodes[5]).is_some());
        let mut sorted = inodes.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), inodes.len());
        assert!(!inodes.contains(&ROOT));
    }

    #[test]
    fn read_spans() {
        assert_eq!(
            read_span(0, 10, 100),
            Some(ReadSpan {
                first: 0,
                last: 0,
                end: 10
            })
        );
        // Straddles two chunks.
        assert_eq!(
            read_span(CHUNK - 4, 8, 3 * CHUNK),
            Some(ReadSpan {
                first: 0,
                last: 1,
                end: CHUNK + 4
            })
        );
        // Ends at the end of the file, in its last partial chunk.
        assert_eq!(
            read_span(CHUNK, 1 << 20, CHUNK + 10),
            Some(ReadSpan {
                first: 1,
                last: 1,
                end: CHUNK + 10
            })
        );
        // Exactly on a chunk boundary stays in the chunk before.
        assert_eq!(read_span(0, CHUNK as u32, 4 * CHUNK).unwrap().last, 0);
        assert_eq!(read_span(100, 10, 100), None);
        assert_eq!(read_span(500, 10, 100), None);
        assert_eq!(read_span(0, 0, 100), None);
        assert_eq!(
            read_span(u64::MAX - 1, u32::MAX, u64::MAX),
            Some(ReadSpan {
                first: (u64::MAX - 1) / CHUNK,
                last: (u64::MAX - 1) / CHUNK,
                end: u64::MAX,
            })
        );
    }

    #[test]
    fn chunk_request_sizes() {
        assert_eq!(chunk_request_size(3 * CHUNK, 0), CHUNK as u32);
        assert_eq!(chunk_request_size(CHUNK + 10, 1), 10);
        assert_eq!(chunk_request_size(CHUNK + 10, 0), CHUNK as u32);
        assert_eq!(chunk_request_size(CHUNK, 1), 0);
    }

    #[test]
    fn assembling_stops_at_a_short_chunk() {
        let first = Arc::new(vec![1; CHUNK as usize]);
        let second = Arc::new(vec![2; 3]);
        let mut parts = vec![(1, Arc::clone(&second)), (0, Arc::clone(&first))];
        let data = assemble(CHUNK - 2, CHUNK + 6, &mut parts);
        assert_eq!(data, [1, 1, 2, 2, 2]);

        // A short first chunk hides what follows it.
        let mut parts = vec![(0, Arc::new(vec![9; 4])), (1, Arc::clone(&first))];
        assert_eq!(assemble(2, CHUNK + 4, &mut parts), [9, 9]);
    }

    #[test]
    fn a_read_requests_its_chunk_and_the_next() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, 3 * CHUNK + 5);
        let (reply, slot) = reply_slot();
        files.read(ino, 10, 20, reply);

        let first = next_request(&mut requests).unwrap();
        assert_eq!(first.flags, FileContentsFlags::RANGE);
        assert_eq!(first.position, 0);
        assert_eq!(first.requested_size, CHUNK as u32);
        assert_eq!(first.data_id, Some(7));
        let prefetch = next_request(&mut requests).unwrap();
        assert_eq!(prefetch.position, CHUNK);
        assert!(next_request(&mut requests).is_none());
        assert!(result(&slot).is_none());

        answer(&files, &first, 4);
        assert_eq!(result(&slot), Some(Ok(vec![4; 20])));

        // The prefetched chunk is ready when asked for, and the one after it is prefetched.
        answer(&files, &prefetch, 5);
        let (reply, slot) = reply_slot();
        files.read(ino, CHUNK, 3, reply);
        assert_eq!(result(&slot), Some(Ok(vec![5; 3])));
        assert_eq!(next_request(&mut requests).unwrap().position, 2 * CHUNK);
    }

    #[test]
    fn the_last_chunk_has_no_prefetch_and_its_own_size() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, CHUNK + 10);
        let (reply, slot) = reply_slot();
        files.read(ino, CHUNK + 2, 100, reply);
        let request = next_request(&mut requests).unwrap();
        assert_eq!((request.position, request.requested_size), (CHUNK, 10));
        assert!(next_request(&mut requests).is_none());
        answer(&files, &request, 8);
        assert_eq!(result(&slot), Some(Ok(vec![8; 8])));
    }

    #[test]
    fn reads_of_a_pending_chunk_share_its_request() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, CHUNK);
        let (first_reply, first) = reply_slot();
        let (second_reply, second) = reply_slot();
        files.read(ino, 0, 4, first_reply);
        files.read(ino, 100, 4, second_reply);
        let request = next_request(&mut requests).unwrap();
        assert!(next_request(&mut requests).is_none());

        let data: Vec<u8> = (0..=255).cycle().take(CHUNK as usize).collect();
        assert!(
            files.handle_response(&FileContentsResponse::new_data_response(
                request.stream_id,
                data
            ))
        );
        assert_eq!(result(&first), Some(Ok(vec![0, 1, 2, 3])));
        assert_eq!(result(&second), Some(Ok(vec![100, 101, 102, 103])));
    }

    #[test]
    fn a_straddling_read_waits_for_both_chunks() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, 2 * CHUNK);
        let (reply, slot) = reply_slot();
        files.read(ino, CHUNK - 3, 6, reply);
        let first = next_request(&mut requests).unwrap();
        let second = next_request(&mut requests).unwrap();
        assert_eq!((first.position, second.position), (0, CHUNK));

        answer(&files, &second, 2);
        assert!(result(&slot).is_none());
        answer(&files, &first, 1);
        assert_eq!(result(&slot), Some(Ok(vec![1, 1, 1, 2, 2, 2])));
    }

    #[test]
    fn a_short_answer_gives_what_arrived() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, 2 * CHUNK);
        let (reply, slot) = reply_slot();
        files.read(ino, 0, 100, reply);
        let request = next_request(&mut requests).unwrap();
        assert!(
            files.handle_response(&FileContentsResponse::new_data_response(
                request.stream_id,
                vec![6; 10]
            ))
        );
        assert_eq!(result(&slot), Some(Ok(vec![6; 10])));
    }

    #[test]
    fn a_failed_chunk_fails_every_waiter_and_can_be_asked_again() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, 2 * CHUNK);
        let (first_reply, first) = reply_slot();
        let (second_reply, second) = reply_slot();
        files.read(ino, 0, 4, first_reply);
        files.read(ino, CHUNK - 2, 4, second_reply);
        let request = next_request(&mut requests).unwrap();
        while next_request(&mut requests).is_some() {}

        assert!(files.handle_response(&FileContentsResponse::new_error(request.stream_id)));
        assert_eq!(result(&first), Some(Err(ReadError::Io)));
        assert_eq!(result(&second), Some(Err(ReadError::Io)));

        // The second read's other chunk may still arrive; nobody is waiting for it.
        let (reply, slot) = reply_slot();
        files.read(ino, 0, 4, reply);
        let retry = next_request(&mut requests).unwrap();
        assert_ne!(retry.stream_id, request.stream_id);
        answer(&files, &retry, 3);
        assert_eq!(result(&slot), Some(Ok(vec![3; 4])));
    }

    #[test]
    fn streams_of_others_are_not_taken() {
        let (files, _requests) = setup();
        assert!(!files.handle_response(&FileContentsResponse::new_error(99)));
    }

    #[test]
    fn reads_at_the_end_are_empty_and_directories_are_not_read() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, 10);
        let (reply, slot_end) = reply_slot();
        files.read(ino, 10, 4, reply);
        assert_eq!(result(&slot_end), Some(Ok(Vec::new())));
        let (reply, slot_zero) = reply_slot();
        files.read(ino, 0, 0, reply);
        assert_eq!(result(&slot_zero), Some(Ok(Vec::new())));
        assert!(next_request(&mut requests).is_none());

        let (reply, slot_directory) = reply_slot();
        files.read(ROOT, 0, 4, reply);
        assert_eq!(result(&slot_directory), Some(Err(ReadError::NotFound)));
        let (reply, slot_missing) = reply_slot();
        files.read(5 << 32 | 3, 0, 4, reply);
        assert_eq!(result(&slot_missing), Some(Err(ReadError::NotFound)));
    }

    #[test]
    fn the_cache_is_bounded_and_forgets_the_least_recently_used() {
        let (files, mut requests) = setup();
        let total = 40;
        let ino = publish_one(&files, total * CHUNK);
        for chunk in 0..total {
            let (reply, slot) = reply_slot();
            files.read(ino, chunk * CHUNK, 1, reply);
            answer_all(&files, &mut requests);
            assert!(matches!(result(&slot), Some(Ok(_))));
            assert!(files.state.locked().cached_bytes <= CACHE_LIMIT);
        }
        // The newest chunks are cached; the first one is gone and is requested again.
        let (reply, slot) = reply_slot();
        files.read(ino, (total - 1) * CHUNK, 1, reply);
        assert!(next_request(&mut requests).is_none());
        assert!(matches!(result(&slot), Some(Ok(_))));
        let (reply, _slot) = reply_slot();
        files.read(ino, 0, 1, reply);
        assert_eq!(next_request(&mut requests).unwrap().position, 0);
    }

    #[test]
    fn dropping_a_generation_fails_its_reads() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, CHUNK);
        let (reply, slot) = reply_slot();
        files.read(ino, 0, 4, reply);
        let request = next_request(&mut requests).unwrap();
        for _ in 0..MAX_GENERATIONS {
            publish_one(&files, 1);
        }
        assert_eq!(result(&slot), Some(Err(ReadError::Io)));
        assert!(
            !files.handle_response(&FileContentsResponse::new_data_response(
                request.stream_id,
                vec![0]
            ))
        );
    }

    #[test]
    fn a_new_connection_fails_the_pending_reads_of_the_old_one() {
        let (files, mut requests) = setup();
        let old = publish_one(&files, 3 * CHUNK);
        // Chunks 0 and 1 are cached, chunk 2 is requested by the prefetch of the read of chunk 1.
        let (reply, cached) = reply_slot();
        files.read(old, 0, 4, reply);
        let (reply, _cached) = reply_slot();
        files.read(old, CHUNK, 4, reply);
        let mut pending_chunk = Vec::new();
        while let Some(request) = next_request(&mut requests) {
            if request.position == 2 * CHUNK {
                pending_chunk.push(request);
            } else {
                answer(&files, &request, 1);
            }
        }
        assert!(matches!(result(&cached), Some(Ok(_))));
        let (reply, pending) = reply_slot();
        files.read(old, 2 * CHUNK, 4, reply);
        assert!(result(&pending).is_none());

        files.connection_started(2);
        assert_eq!(result(&pending), Some(Err(ReadError::Io)));
        assert!(
            !files.handle_response(&FileContentsResponse::new_data_response(
                pending_chunk[0].stream_id,
                vec![0]
            ))
        );

        // Files of the earlier connection fail from then on, cached or not.
        let (reply, cached_again) = reply_slot();
        files.read(old, 0, 4, reply);
        assert_eq!(result(&cached_again), Some(Err(ReadError::Io)));
        // Those of the new connection work.
        let published = files.publish(2, &[file("n", None, Some(4))], None);
        let directory = files
            .lookup(ROOT, &published.number.to_string())
            .unwrap()
            .ino;
        let ino = files.lookup(directory, "n").unwrap().ino;
        let (reply, fresh) = reply_slot();
        files.read(ino, 0, 4, reply);
        let request = next_request(&mut requests).unwrap();
        answer(&files, &request, 1);
        assert_eq!(result(&fresh), Some(Ok(vec![1; 4])));
    }

    #[test]
    fn shutdown_fails_what_is_pending_and_refuses_more() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, CHUNK);
        let (reply, pending) = reply_slot();
        files.read(ino, 0, 4, reply);
        assert!(next_request(&mut requests).is_some());
        files.shutdown();
        assert_eq!(result(&pending), Some(Err(ReadError::Io)));
        let (reply, later) = reply_slot();
        files.read(ino, 0, 4, reply);
        assert_eq!(result(&later), Some(Err(ReadError::Io)));
    }

    #[test]
    fn an_unsent_request_can_be_failed() {
        let (files, mut requests) = setup();
        let ino = publish_one(&files, CHUNK);
        let (reply, slot) = reply_slot();
        files.read(ino, 0, 4, reply);
        let request = next_request(&mut requests).unwrap();
        files.fail_stream(request.stream_id);
        assert_eq!(result(&slot), Some(Err(ReadError::Io)));
    }
}
