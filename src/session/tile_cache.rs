//! Graphics pipeline tiles kept between connections, so a reconnect repaints from them.
//!
//! With the graphics pipeline, Windows stores tiles in the client's bitmap cache and pastes them
//! again. A new connection starts with an empty cache, so the server sends every tile again,
//! unless the client offers the tiles it still has (MS-RDPEGFX 3.3.1.5, `CacheImportOffer`).
//! IronRDP's pipeline client does that with a [`PersistentCacheStore`]; this is one in memory,
//! shared by the sessions of this process.
//!
//! Memory: a connection's tiles are handed to it when it starts and the rest are freed, so the
//! store only holds tiles between the end of one connection and the start of the next. It keeps
//! the [`MAX_STORES`] most recently used connections, and at most [`MAX_BYTES`] in all.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use crate::sync::LockExt;

use ironrdp_egfx::cache::{
    CachedBitmap, PersistentCacheEntry, PersistentCacheError, PersistentCacheStore,
};
use ironrdp_egfx::pdu::CacheEntryMetadata;

/// Connections whose tiles are kept.
const MAX_STORES: usize = 4;
/// The most tile data kept in all. One connection's cache holds at most 16 MB.
const MAX_BYTES: usize = 64 * 1024 * 1024;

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

/// Every connection's saved tiles, the most recently saved last.
#[derive(Debug, Default)]
pub(super) struct Registry {
    stores: VecDeque<(StoreKey, Tiles)>,
}

impl Registry {
    fn bytes(&self) -> usize {
        self.stores.iter().map(|(_, tiles)| tiles.bytes).sum()
    }

    fn get_mut(&mut self, key: &StoreKey) -> Option<&mut Tiles> {
        self.stores
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, tiles)| tiles)
    }

    fn remove(&mut self, key: &StoreKey) {
        self.stores.retain(|(k, _)| k != key);
    }

    /// Replaces `key`'s tiles, then drops the least recently saved stores beyond the limits.
    fn save(&mut self, key: StoreKey, tiles: Tiles) {
        self.remove(&key);
        self.stores.push_back((key, tiles));
        while self.stores.len() > MAX_STORES || (self.stores.len() > 1 && self.bytes() > MAX_BYTES)
        {
            self.stores.pop_front();
        }
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    stores: VecDeque::new(),
});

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
}

impl PersistentCacheStore for TileStore {
    fn entries(&mut self) -> Result<Vec<CacheEntryMetadata>, PersistentCacheError> {
        Ok(self.with(|registry| {
            registry.get_mut(&self.key).map_or_else(Vec::new, |tiles| {
                tiles
                    .order
                    .iter()
                    .filter_map(|key| tiles.by_key.get(key))
                    .map(|entry| CacheEntryMetadata {
                        cache_key: entry.cache_key,
                        bitmap_len: u32::try_from(entry.data.len()).unwrap_or(u32::MAX),
                    })
                    .collect()
            })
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
        self.with(|registry| registry.remove(&self.key));
    }

    fn save(&mut self, entries: &[CachedBitmap<'_>]) -> Result<(), PersistentCacheError> {
        let mut tiles = Tiles::default();
        for entry in entries {
            if tiles.by_key.contains_key(&entry.cache_key) {
                continue;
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
        self.with(|registry| registry.save(self.key.clone(), tiles));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(user: &str, registry: &'static Mutex<Registry>) -> TileStore {
        TileStore {
            key: StoreKey::new("Host", 3389, None, user),
            registry,
        }
    }

    fn registry() -> &'static Mutex<Registry> {
        Box::leak(Box::default())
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
    fn only_the_most_recent_stores_are_kept() {
        let registry = registry();
        for n in 0..=MAX_STORES {
            save(&mut store(&format!("user{n}"), registry), &[tile(1, 16)]);
        }
        assert!(
            offered(&mut store("user0", registry)).is_empty(),
            "oldest dropped"
        );
        for n in 1..=MAX_STORES {
            assert_eq!(offered(&mut store(&format!("user{n}"), registry)), [1]);
        }
    }

    #[test]
    fn the_byte_limit_drops_the_oldest() {
        let registry = registry();
        let big = MAX_BYTES / 2 + 1;
        save(&mut store("a", registry), &[tile(1, big)]);
        save(&mut store("b", registry), &[tile(2, big)]);
        assert!(offered(&mut store("a", registry)).is_empty());
        assert_eq!(offered(&mut store("b", registry)), [2]);
    }
}
