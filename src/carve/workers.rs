//! The carve's work on other threads (see `CarveOptions::threads`).
//!
//! The source is read on the thread that carves, a block at a time, and the scan decides about
//! each chunk magic in order, as with one thread. What goes to the workers is decoding the
//! chunks in NTFS-compressed data, which is most of the time a carve of a compressed volume
//! takes. What a decode gives depends on the bytes it decodes, on the cluster size it tries
//! first (the one that worked last) and on how much decoding the source has left (see
//! `compressed::decode_chunk`). So the candidates after the one the scan is at are decoded
//! ahead, each with the cluster size of the moment and as much decoding as it needs. The scan
//! takes a decode done ahead only when it would have decoded the same: the cluster size it
//! would try first is the same, and it has enough decoding left for all of that decode's work.
//! Else it decodes the candidate itself. So what the carve finds is the same with any number
//! of threads.
//!
//! The search for chunk magics stays on the carving thread: in a raw image it is as fast as
//! reading the image from memory, and splitting it across threads made a carve slower.
//!
//! Decoding ahead is limited as the scan's own decoding is, by a budget of its own: a candidate
//! that the scan skips (its bytes are another chunk's data) costs that budget too. So a crafted
//! source costs at most twice the decoding that it costs with one thread.

use std::collections::VecDeque;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering::Relaxed;

use super::compressed::{self, DecodedChunk};
use super::lznt1::Clusters;
use crate::evtx_parser::EVTX_CHUNK_SIZE;

/// How many candidates are decoded ahead for each worker, and at most in all: each holds a
/// chunk's 64 KiB until the scan comes to it.
const AHEAD_PER_THREAD: usize = 16;
const MAX_AHEAD: usize = 256;

/// The threads that the carve's work goes to.
pub(super) struct Workers {
    #[cfg(feature = "multithreading")]
    pool: Option<rayon::ThreadPool>,
}

impl Workers {
    /// `threads` workers, or none for one thread (or a build without `multithreading`).
    pub(super) fn new(threads: usize) -> Workers {
        #[cfg(feature = "multithreading")]
        {
            let pool = (threads > 1)
                .then(|| {
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .thread_name(|n| format!("evtx-carve-{n}"))
                        .build()
                })
                .and_then(|pool| {
                    pool.map_err(|err| {
                        log::warn!("carving: no worker threads, carving on one thread: {err}")
                    })
                    .ok()
                });
            Workers { pool }
        }
        #[cfg(not(feature = "multithreading"))]
        {
            let _ = threads;
            Workers {}
        }
    }

    /// Whether there are workers.
    pub(super) fn are_there(&self) -> bool {
        self.threads() > 1
    }

    fn threads(&self) -> usize {
        #[cfg(feature = "multithreading")]
        if let Some(pool) = &self.pool {
            return pool.current_num_threads();
        }
        1
    }

    /// `f` of each of `items`, in order, on the workers.
    fn map<I: Sync, T: Send>(&self, items: &[I], f: impl Fn(&I) -> T + Sync + Send) -> Vec<T> {
        #[cfg(feature = "multithreading")]
        if let Some(pool) = &self.pool {
            use rayon::prelude::*;
            return pool.install(|| items.par_iter().map(f).collect());
        }
        items.iter().map(f).collect()
    }
}

/// A candidate to decode ahead: where its magic is in the block, the bytes it is decoded from,
/// and where they start in the source.
pub(super) struct Candidate<'a> {
    pub(super) at: usize,
    pub(super) input: &'a [u8],
    pub(super) start: u64,
}

/// A decode done ahead (see the module's documentation).
struct Ahead {
    at: usize,
    /// The cluster size it tried first, and the one that the scan tries first after it.
    tried_first: Option<Clusters>,
    tried_first_after: Option<Clusters>,
    /// `None` when the budget for decoding ahead ran out before it.
    done: Option<Done>,
}

struct Done {
    chunk: Option<DecodedChunk>,
    bytes: Vec<u8>,
    work: u64,
}

/// The chunks in NTFS-compressed data decoded ahead of the scan, in the order of their magics
/// in the block being scanned.
pub(super) struct DecodedAhead {
    ahead: VecDeque<Ahead>,
    /// What may still be decoded ahead.
    budget: u64,
}

impl DecodedAhead {
    pub(super) fn new(budget: u64) -> DecodedAhead {
        DecodedAhead {
            ahead: VecDeque::new(),
            budget,
        }
    }

    /// Adds to what may be decoded ahead as the scan's own budget grows, for each block.
    pub(super) fn add_budget(&mut self, bytes: u64) {
        self.budget = self.budget.saturating_add(bytes);
    }

    /// Forgets the decodes of the block scanned: the next block's magics are counted anew.
    pub(super) fn next_block(&mut self) {
        self.ahead.clear();
    }

    /// Whether the candidate whose magic is at `at` is to be decoded ahead with the next ones:
    /// no decode ahead is waiting for it or past it.
    pub(super) fn wants(&self, workers: &Workers, at: usize) -> bool {
        workers.threads() > 1 && self.budget > 0 && self.ahead.back().is_none_or(|a| a.at < at)
    }

    /// How many candidates to decode ahead at once.
    pub(super) fn batch(workers: &Workers) -> usize {
        (workers.threads() * AHEAD_PER_THREAD).min(MAX_AHEAD)
    }

    /// Decodes `candidates`, in order, on the workers, trying `tried_first` first, as the scan
    /// would if it came to them now.
    pub(super) fn decode(
        &mut self,
        workers: &Workers,
        candidates: &[Candidate<'_>],
        tried_first: Option<Clusters>,
    ) {
        // It can go below zero by the work of the decodes under way when it runs out.
        let budget = AtomicI64::new(i64::try_from(self.budget).unwrap_or(i64::MAX));
        let decoded = workers.map(candidates, |candidate| {
            let done = (budget.load(Relaxed) > 0).then(|| {
                let mut bytes = vec![0u8; EVTX_CHUNK_SIZE];
                let mut clusters = tried_first;
                let mut left = u64::MAX;
                let chunk = compressed::decode_chunk(
                    candidate.input,
                    candidate.start,
                    &mut clusters,
                    &mut left,
                    &mut bytes,
                );
                let work = u64::MAX - left;
                budget.fetch_sub(i64::try_from(work).unwrap_or(i64::MAX), Relaxed);
                (Done { chunk, bytes, work }, clusters)
            });
            Ahead {
                at: candidate.at,
                tried_first,
                tried_first_after: done.as_ref().map_or(tried_first, |(_, after)| *after),
                done: done.map(|(done, _)| done),
            }
        });
        self.budget = u64::try_from(budget.into_inner()).unwrap_or(0);
        self.ahead.extend(decoded);
    }

    /// Decodes the candidate whose magic is at `at` as [`compressed::decode_chunk`] does, into
    /// `chunk`: from the decode done ahead when that is the same, else here.
    pub(super) fn decode_chunk(
        &mut self,
        at: usize,
        input: &[u8],
        start: u64,
        preferred: &mut Option<Clusters>,
        budget: &mut u64,
        chunk: &mut Vec<u8>,
    ) -> Option<DecodedChunk> {
        while self.ahead.front().is_some_and(|ahead| ahead.at < at) {
            self.ahead.pop_front();
        }
        if let Some(ahead) = self.ahead.front()
            && ahead.at == at
        {
            let ahead = self.ahead.pop_front()?;
            // Each way it tried checked the budget for at most a chunk's worth of decoding
            // after the work before it, and none ran out with this much.
            match ahead.done {
                Some(done)
                    if ahead.tried_first == *preferred
                        && *budget >= done.work.saturating_add(EVTX_CHUNK_SIZE as u64) =>
                {
                    *preferred = ahead.tried_first_after;
                    *budget -= done.work;
                    *chunk = done.bytes;
                    return done.chunk;
                }
                _ => {}
            }
        }
        compressed::decode_chunk(input, start, preferred, budget, chunk)
    }
}
