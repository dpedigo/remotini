//! Decodes the tiles of a RemoteFX Progressive region on several threads. A region can hold
//! thousands of tiles (a full 1920x1080 frame is about 2,000) at about 50 µs each on one thread,
//! which holds the session loop for tens of milliseconds. The session thread decodes one share
//! itself and waits for the others.
//!
//! Four threads at most: on 8 cores, 4 threads decode a region 3 times faster for 12% more CPU,
//! 8 threads 4.4 times faster for 37% more. Threads are started per region and end with it; a small
//! region is decoded on the session thread alone. The shares wait in a queue that every thread
//! takes from, so a thread that cannot be started leaves its share to the others.

use std::sync::Mutex;

use ironrdp::graphics::progressive::{TileExecutor, TileJob};

use crate::sync::LockExt;

/// The most threads one region is decoded on, the session thread included.
const MAX_THREADS: usize = 4;

/// The fewest tiles a thread gets: a region with fewer is not split. Starting a thread costs far
/// less than decoding this many tiles.
const MIN_TILES_PER_THREAD: usize = 8;

pub(super) struct TileThreads {
    threads: usize,
}

impl TileThreads {
    /// `None` on a machine with a single core, where only the session thread decodes.
    pub(super) fn new() -> Option<Self> {
        let threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_THREADS);
        (threads > 1).then_some(Self { threads })
    }

    /// How many threads decode a region of `tiles` tiles.
    fn threads_for(&self, tiles: usize) -> usize {
        self.threads.min(tiles / MIN_TILES_PER_THREAD).max(1)
    }
}

impl TileExecutor for TileThreads {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        let threads = self.threads_for(jobs.len());
        let share = jobs.len().div_ceil(threads).max(1);
        run_shares(
            jobs.chunks_mut(share).collect(),
            threads,
            || std::thread::Builder::new().name("tile-decode".to_owned()),
            TileJob::run,
        );
    }
}

/// Runs `job` on every item of `shares`, on the calling thread and up to `threads - 1` threads
/// from `builder`. When a thread cannot be started, the others take its share.
fn run_shares<T: Send>(
    shares: Vec<&mut [T]>,
    threads: usize,
    builder: impl Fn() -> std::thread::Builder,
    job: impl Fn(&mut T) + Sync,
) {
    let queue = Mutex::new(shares);
    let work = || {
        while let Some(share) = queue.locked().pop() {
            share.iter_mut().for_each(&job);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            if let Err(error) = builder().spawn_scoped(scope, work) {
                tracing::warn!(%error, "could not start a tile decoding thread");
                break;
            }
        }
        work();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_regions_with_enough_tiles() {
        let pool = TileThreads {
            threads: MAX_THREADS,
        };
        assert_eq!(pool.threads_for(0), 1);
        assert_eq!(pool.threads_for(MIN_TILES_PER_THREAD * 2 - 1), 1);
        assert_eq!(pool.threads_for(MIN_TILES_PER_THREAD * 2), 2);
        assert_eq!(pool.threads_for(2_000), MAX_THREADS);
    }

    fn run_all(threads: usize, builder: impl Fn() -> std::thread::Builder) -> Vec<u32> {
        let mut jobs = vec![0u32; 100];
        run_shares(jobs.chunks_mut(10).collect(), threads, builder, |job| {
            *job += 1;
        });
        jobs
    }

    #[test]
    fn every_job_runs_once_on_several_threads() {
        assert_eq!(run_all(4, std::thread::Builder::new), vec![1; 100]);
    }

    #[test]
    fn a_thread_that_cannot_start_leaves_its_share_to_the_others() {
        // No system gives a thread a stack this large.
        let refused = || std::thread::Builder::new().stack_size(usize::MAX / 2);
        assert!(
            std::thread::scope(|scope| refused().spawn_scoped(scope, || ()).is_err()),
            "the test needs a spawn that fails"
        );
        assert_eq!(run_all(4, refused), vec![1; 100]);
    }
}
