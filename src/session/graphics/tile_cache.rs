//! Graphics pipeline tiles kept between connections, so a reconnect repaints from them.
//!
//! With the graphics pipeline, Windows stores tiles in the client's bitmap cache and pastes them
//! again. A new connection starts with an empty cache, so the server sends every tile again,
//! unless the client offers the tiles it still has (MS-RDPEGFX 3.3.1.5, `CacheImportOffer`).
//! IronRDP's pipeline client does that with a [`PersistentCacheStore`]; this is one in memory,
//! shared by the sessions of this process.
//!
//! A connection's tiles are handed to it when it starts and the rest are freed, so the store only
//! holds tiles between the end of one connection and the start of the next. One shared budget,
//! [`MAX_BYTES`], holds one full import of 64x64 tiles ([`MAX_CACHE_IMPORT_ENTRIES`] tiles).
//! Each connection keeps at most [`MAX_CACHE_IMPORT_ENTRIES`] of its most recently used tiles,
//! and never an entry larger than [`MAX_CACHE_IMPORT_ENTRY_BYTES`]. The connection saved last
//! gets the budget first; older connections keep what still fits, trimmed from their least
//! recently used end, and a store trimmed to nothing is removed. A store not used for
//! [`IDLE_TIMEOUT`] after it was saved is dropped by a helper thread that waits until the next
//! expiry. When a significant amount is dropped, that thread checks whether RSS fell by a
//! meaningful part of that amount and calls `malloc_trim` if it did not: never the session
//! thread, which `malloc_trim` could hold for milliseconds on a large heap.

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use crate::sync::LockExt;

use ironrdp_egfx::cache::{
    CachedBitmap, MAX_CACHE_IMPORT_ENTRIES, MAX_CACHE_IMPORT_ENTRY_BYTES, PersistentCacheEntry,
    PersistentCacheError, PersistentCacheStore,
};
use ironrdp_egfx::pdu::CacheEntryMetadata;

/// The most tile data kept in all: one full import of 64x64 tiles.
const MAX_BYTES: usize = MAX_CACHE_IMPORT_ENTRIES * 64 * 64 * 4;
/// A store not used for this long after it was saved is dropped.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Dropping this much data is worth checking whether the allocator returned it.
const MEMORY_TRIM_THRESHOLD: usize = 8 * 1024 * 1024;

/// Whose tiles: tiles from one account are never offered on another's connection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct StoreKey {
    host: String,
    port: u16,
    domain: String,
    username: String,
}

impl StoreKey {
    pub(super) fn new(host: &str, port: u16, domain: Option<&str>, username: &str) -> Self {
        Self {
            host: host.to_ascii_lowercase(),
            port,
            domain: domain.unwrap_or_default().to_lowercase(),
            username: username.to_lowercase(),
        }
    }
}

/// One connection's saved tiles, most recently used first.
#[derive(Debug, Default)]
struct Tiles {
    order: Vec<u64>,
    by_key: HashMap<u64, PersistentCacheEntry>,
    bytes: usize,
}

impl Tiles {
    fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// Drops entries from the least recently used end until the tiles fit in `max_bytes`.
    fn trim_to_bytes(&mut self, max_bytes: usize) {
        while self.bytes > max_bytes {
            let Some(key) = self.order.pop() else {
                break;
            };
            if let Some(entry) = self.by_key.remove(&key) {
                self.bytes -= entry.data.len();
            }
        }
    }
}

/// One connection's tiles and when they were saved.
struct SavedStore {
    key: StoreKey,
    tiles: Tiles,
    saved_at: Instant,
}

/// Freed memory the expiry thread should make sure goes back to the OS.
#[derive(Debug)]
struct Release {
    freed: usize,
    /// The resident set size before the first of these frees, when it could be read.
    rss_before: Option<usize>,
}

/// Every connection's saved tiles, the most recently saved last.
struct Registry {
    stores: VecDeque<SavedStore>,
    /// Queued by a large free, for the expiry thread.
    pending_release: Option<Release>,
    /// Total bytes allowed across all stores.
    max_bytes: usize,
    /// Injectable time source for tests; `None` uses the real clock.
    clock: Option<Box<dyn Fn() -> Instant + Send>>,
}

impl Registry {
    const fn new() -> Self {
        Self {
            stores: VecDeque::new(),
            pending_release: None,
            max_bytes: MAX_BYTES,
            clock: None,
        }
    }

    fn now(&self) -> Instant {
        match &self.clock {
            Some(clock) => clock(),
            None => Instant::now(),
        }
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.stores.iter().map(|store| store.tiles.bytes).sum()
    }

    fn get_mut(&mut self, key: &StoreKey) -> Option<&mut Tiles> {
        self.stores
            .iter_mut()
            .find(|store| &store.key == key)
            .map(|store| &mut store.tiles)
    }

    /// Removes `key`'s tiles and returns how many bytes that freed.
    fn remove(&mut self, key: &StoreKey) -> usize {
        let Some(index) = self.stores.iter().position(|store| &store.key == key) else {
            return 0;
        };
        self.stores
            .remove(index)
            .map_or(0, |store| store.tiles.bytes)
    }

    /// Drops stores idle since before `IDLE_TIMEOUT` and returns how many bytes that freed.
    fn expire(&mut self, now: Instant) -> usize {
        let mut freed = 0;
        self.stores.retain(|store| {
            let expired = now.saturating_duration_since(store.saved_at) >= IDLE_TIMEOUT;
            if expired {
                freed += store.tiles.bytes;
            }
            !expired
        });
        freed
    }

    /// The resident set size before a change, read only when the registry holds enough that
    /// dropping it could reach [`MEMORY_TRIM_THRESHOLD`] (it never frees more than it holds).
    fn rss_before_release(&self) -> Option<usize> {
        let held: usize = self.stores.iter().map(|store| store.tiles.bytes).sum();
        (held >= MEMORY_TRIM_THRESHOLD)
            .then(resident_bytes)
            .flatten()
    }

    /// Queues `freed` bytes for [`release_memory`] when they reach [`MEMORY_TRIM_THRESHOLD`];
    /// returns whether anything is queued.
    fn queue_release(&mut self, freed: usize, rss_before: Option<usize>) -> bool {
        if freed >= MEMORY_TRIM_THRESHOLD {
            match &mut self.pending_release {
                Some(release) => release.freed += freed,
                None => self.pending_release = Some(Release { freed, rss_before }),
            }
        }
        self.pending_release.is_some()
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.stores
            .iter()
            .filter_map(|store| store.saved_at.checked_add(IDLE_TIMEOUT))
            .min()
    }

    /// Replaces `key`'s tiles, then trims stores from newest to oldest to fit the budget.
    fn save(&mut self, key: StoreKey, tiles: Tiles, now: Instant) -> usize {
        let mut freed = self.remove(&key);
        if !tiles.is_empty() {
            self.stores.push_back(SavedStore {
                key,
                tiles,
                saved_at: now,
            });
        }

        let mut remaining = self.max_bytes;
        let mut index = self.stores.len();
        while index > 0 {
            index -= 1;
            let store = &mut self.stores[index];
            let before = store.tiles.bytes;
            store.tiles.trim_to_bytes(remaining);
            let after = store.tiles.bytes;
            freed += before - after;
            if store.tiles.is_empty() {
                self.stores.remove(index);
            } else {
                remaining -= after;
            }
        }
        freed
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());
static WAKE: Condvar = Condvar::new();

fn start_expiry_thread() {
    static START: Once = Once::new();
    START.call_once(|| {
        let result = std::thread::Builder::new()
            .name("tile-cache-expiry".to_owned())
            .spawn(expiry_loop);
        if let Err(error) = result {
            tracing::warn!(%error, "could not start the graphics cache expiry thread");
        }
    });
}

fn expiry_loop() {
    let mut registry = REGISTRY.locked();
    loop {
        let now = registry.now();
        let rss_before = registry.rss_before_release();
        let freed = registry.expire(now);
        registry.queue_release(freed, rss_before);
        if let Some(release) = registry.pending_release.take() {
            drop(registry);
            release_memory(&release);
            registry = REGISTRY.locked();
            continue;
        }
        match registry.next_expiry() {
            None => {
                registry = WAKE.wait(registry).unwrap_or_else(PoisonError::into_inner);
            }
            Some(expires_at) => {
                let wait = expires_at.saturating_duration_since(now);
                let (guard, _) = WAKE
                    .wait_timeout(registry, wait)
                    .unwrap_or_else(PoisonError::into_inner);
                registry = guard;
            }
        }
    }
}

fn resident_bytes() -> Option<usize> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: `sysconf` with `_SC_PAGESIZE` has no preconditions and does not dereference pointers.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = usize::try_from(page_size).ok().filter(|&size| size > 0)?;
    pages.checked_mul(page_size)
}

fn release_memory(release: &Release) {
    let rss_returned = match (release.rss_before, resident_bytes()) {
        (Some(before), Some(after)) => before.saturating_sub(after) >= release.freed / 2,
        _ => false,
    };
    if !rss_returned {
        // SAFETY: `malloc_trim(0)` only asks the allocator to return free heap pages to the OS.
        unsafe { libc::malloc_trim(0) };
    }
}

/// The [`PersistentCacheStore`] of one connection.
pub(super) struct TileStore {
    key: StoreKey,
    registry: &'static Mutex<Registry>,
}

impl TileStore {
    pub(super) fn new(key: StoreKey) -> Self {
        Self {
            key,
            registry: &REGISTRY,
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Registry) -> T) -> T {
        f(&mut self.registry.locked())
    }

    /// Runs `f` after expiring idle stores, and leaves a significant amount dropped to the expiry
    /// thread to release. `f` returns its result and the bytes it freed.
    fn with_release<T>(&self, f: impl FnOnce(&mut Registry) -> (T, usize)) -> T {
        let mut registry = self.registry.locked();
        let rss_before = registry.rss_before_release();
        let now = registry.now();
        let expired = registry.expire(now);
        let (out, freed_by_f) = f(&mut registry);
        if registry.queue_release(expired + freed_by_f, rss_before) {
            start_expiry_thread();
            WAKE.notify_one();
        }
        out
    }
}

impl PersistentCacheStore for TileStore {
    fn entries(&mut self) -> Result<Vec<CacheEntryMetadata>, PersistentCacheError> {
        Ok(self.with_release(|registry| {
            let entries = registry.get_mut(&self.key).map_or_else(Vec::new, |tiles| {
                tiles
                    .order
                    .iter()
                    .filter_map(|key| tiles.by_key.get(key))
                    .map(|entry| CacheEntryMetadata {
                        cache_key: entry.cache_key,
                        bitmap_len: u32::try_from(entry.data.len()).unwrap_or(u32::MAX),
                    })
                    .collect()
            });
            (entries, 0)
        }))
    }

    /// Hands the tile over: the connection's cache holds it from now on.
    fn load(
        &mut self,
        cache_key: u64,
    ) -> Result<Option<PersistentCacheEntry>, PersistentCacheError> {
        Ok(self.with(|registry| {
            let tiles = registry.get_mut(&self.key)?;
            let entry = tiles.by_key.remove(&cache_key)?;
            tiles.bytes -= entry.data.len();
            Some(entry)
        }))
    }

    /// The server took what it wanted; the rest would only be offered again unchanged.
    fn import_finished(&mut self) {
        self.with_release(|registry| {
            let freed = registry.remove(&self.key);
            ((), freed)
        });
    }

    fn save(&mut self, entries: &[CachedBitmap<'_>]) -> Result<(), PersistentCacheError> {
        let max_bytes = self.registry.locked().max_bytes;
        let mut tiles = Tiles::default();
        for entry in entries {
            if entry.data.len() > MAX_CACHE_IMPORT_ENTRY_BYTES {
                continue;
            }
            if tiles.by_key.contains_key(&entry.cache_key) {
                continue;
            }
            if tiles.order.len() >= MAX_CACHE_IMPORT_ENTRIES {
                break;
            }
            if tiles.bytes.saturating_add(entry.data.len()) > max_bytes {
                break;
            }
            tiles.order.push(entry.cache_key);
            tiles.bytes += entry.data.len();
            tiles.by_key.insert(
                entry.cache_key,
                PersistentCacheEntry {
                    cache_key: entry.cache_key,
                    width: entry.width,
                    height: entry.height,
                    data: entry.data.to_vec(),
                },
            );
        }
        tracing::debug!(
            tiles = tiles.order.len(),
            bytes = tiles.bytes,
            "kept the graphics cache for the next connection"
        );
        let key = self.key.clone();
        self.with_release(|registry| {
            let now = registry.now();
            let freed = registry.save(key, tiles, now);
            ((), freed)
        });
        start_expiry_thread();
        WAKE.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn registry() -> &'static Mutex<Registry> {
        Box::leak(Box::new(Mutex::new(Registry::new())))
    }

    fn limited_registry(max_bytes: usize) -> &'static Mutex<Registry> {
        Box::leak(Box::new(Mutex::new(Registry {
            max_bytes,
            ..Registry::new()
        })))
    }

    fn timed_registry(offset_ms: Arc<AtomicU64>) -> &'static Mutex<Registry> {
        let base = Instant::now();
        Box::leak(Box::new(Mutex::new(Registry {
            clock: Some(Box::new(move || {
                base + Duration::from_millis(offset_ms.load(Ordering::Relaxed))
            })),
            ..Registry::new()
        })))
    }

    fn store(user: &str, registry: &'static Mutex<Registry>) -> TileStore {
        TileStore {
            key: StoreKey::new("Host", 3389, None, user),
            registry,
        }
    }

    fn tile(key: u64, bytes: usize) -> (u64, Vec<u8>) {
        (key, vec![u8::try_from(key % 256).unwrap(); bytes])
    }

    fn save(store: &mut TileStore, tiles: &[(u64, Vec<u8>)]) {
        let bitmaps: Vec<CachedBitmap<'_>> = tiles
            .iter()
            .map(|(key, data)| CachedBitmap {
                cache_key: *key,
                width: 1,
                height: 1,
                data,
            })
            .collect();
        store.save(&bitmaps).unwrap();
    }

    fn offered(store: &mut TileStore) -> Vec<u64> {
        store
            .entries()
            .unwrap()
            .iter()
            .map(|e| e.cache_key)
            .collect()
    }

    #[test]
    fn the_next_connection_gets_the_tiles_and_the_store_lets_go() {
        let registry = registry();
        let mut first = store("alice", registry);
        assert!(offered(&mut first).is_empty(), "nothing saved yet");
        save(&mut first, &[tile(7, 16), tile(3, 16), tile(7, 16)]);

        let mut next = store("Alice", registry);
        assert_eq!(offered(&mut next), [7, 3], "most recent first, once each");
        let loaded = next.load(3).unwrap().unwrap();
        assert_eq!(loaded.data, vec![3; 16]);
        assert!(next.load(3).unwrap().is_none(), "handed over, not copied");
        next.import_finished();
        assert!(offered(&mut next).is_empty());
        assert_eq!(registry.lock().unwrap().bytes(), 0);
    }

    #[test]
    fn a_large_release_is_left_to_the_expiry_thread() {
        let registry = registry();
        let tiles: Vec<(u64, Vec<u8>)> = (0..200).map(|key| tile(key, 64 * 1024)).collect();
        save(&mut store("alice", registry), &tiles);
        assert!(registry.lock().unwrap().pending_release.is_none());

        // The next connection runs on the session thread: what it frees is only queued.
        let mut next = store("alice", registry);
        assert_eq!(offered(&mut next).len(), 200);
        next.import_finished();
        let pending = registry.lock().unwrap().pending_release.take();
        assert!(pending.is_some_and(|release| release.freed >= MEMORY_TRIM_THRESHOLD));
    }

    #[test]
    fn other_accounts_and_hosts_get_nothing() {
        let registry = registry();
        save(&mut store("alice", registry), &[tile(1, 16)]);
        assert!(offered(&mut store("bob", registry)).is_empty());
        let mut other_host = TileStore {
            key: StoreKey::new("other", 3389, None, "alice"),
            registry,
        };
        assert!(offered(&mut other_host).is_empty());
        let mut other_domain = TileStore {
            key: StoreKey::new("host", 3389, Some("CORP"), "alice"),
            registry,
        };
        assert!(offered(&mut other_domain).is_empty());
    }

    #[test]
    fn a_connection_keeps_its_most_recently_used_tiles_up_to_the_limit() {
        let registry = registry();
        let total = MAX_CACHE_IMPORT_ENTRIES + 10;
        let tiles: Vec<(u64, Vec<u8>)> = (0..total as u64).map(|key| tile(key, 4)).collect();
        save(&mut store("alice", registry), &tiles);

        let offered = offered(&mut store("alice", registry));
        assert_eq!(offered.len(), MAX_CACHE_IMPORT_ENTRIES);
        assert_eq!(offered.first(), Some(&0));
        assert_eq!(offered.last(), Some(&(MAX_CACHE_IMPORT_ENTRIES as u64 - 1)));
        assert!(!offered.contains(&(MAX_CACHE_IMPORT_ENTRIES as u64)));
    }

    #[test]
    fn oversized_tiles_are_skipped() {
        let registry = registry();
        let oversized = vec![0; MAX_CACHE_IMPORT_ENTRY_BYTES + 1];
        let largest = vec![0; MAX_CACHE_IMPORT_ENTRY_BYTES];
        let mut alice = store("alice", registry);
        save(
            &mut alice,
            &[(1, oversized), (2, largest), (3, vec![0; 16])],
        );
        assert_eq!(offered(&mut alice), [2, 3]);
    }

    #[test]
    fn newest_store_gets_the_budget_and_older_stores_trim_from_the_lru_end() {
        let registry = limited_registry(100);
        save(
            &mut store("old", registry),
            &[tile(1, 40), tile(2, 30), tile(3, 20)],
        );
        save(&mut store("new", registry), &[tile(10, 40), tile(11, 20)]);

        assert_eq!(offered(&mut store("new", registry)), [10, 11]);
        assert_eq!(
            offered(&mut store("old", registry)),
            [1],
            "least recently used tiles dropped first, not the whole store"
        );
        assert_eq!(registry.lock().unwrap().bytes(), 100);
    }

    #[test]
    fn stores_trimmed_to_nothing_and_empty_saves_are_removed() {
        let registry = limited_registry(100);
        save(&mut store("oldest", registry), &[tile(1, 20)]);
        save(&mut store("older", registry), &[tile(2, 40)]);
        save(&mut store("newest", registry), &[tile(3, 60)]);

        assert_eq!(offered(&mut store("newest", registry)), [3]);
        assert_eq!(offered(&mut store("older", registry)), [2]);
        assert!(offered(&mut store("oldest", registry)).is_empty());
        assert_eq!(registry.lock().unwrap().stores.len(), 2);

        save(&mut store("older", registry), &[]);
        assert_eq!(registry.lock().unwrap().stores.len(), 1);
        assert!(offered(&mut store("older", registry)).is_empty());
    }

    #[test]
    fn idle_stores_expire_after_the_timeout() {
        let offset = Arc::new(AtomicU64::new(0));
        let registry = timed_registry(Arc::clone(&offset));
        let mut alice = store("alice", registry);
        save(&mut alice, &[tile(1, 16)]);

        offset.store(30 * 60 * 1000 - 1, Ordering::Relaxed);
        assert_eq!(
            offered(&mut alice),
            [1],
            "still fresh just before the timeout"
        );

        offset.store(30 * 60 * 1000, Ordering::Relaxed);
        assert!(offered(&mut alice).is_empty(), "expired at the timeout");
        assert_eq!(registry.lock().unwrap().bytes(), 0);
        assert!(registry.lock().unwrap().stores.is_empty());
    }

    #[test]
    fn a_newer_store_gets_the_budget_before_an_older_one() {
        let registry = limited_registry(100);
        let mut old = store("old", registry);
        save(&mut old, &[tile(1, 30), tile(2, 30)]);
        let mut new = store("new", registry);
        save(&mut new, &[tile(3, 60), tile(4, 50)]);

        assert_eq!(
            offered(&mut new),
            [3],
            "the newest connection does not copy a tile it must drop"
        );
        assert_eq!(
            offered(&mut old),
            [1],
            "the older store keeps only what fits"
        );
        assert_eq!(registry.lock().unwrap().bytes(), 90);
    }
}
