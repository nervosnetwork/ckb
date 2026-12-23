//! Scoped OS-thread parallel executor injected by `runtime::pool` into
//! `policy::chain` for large detached-block compaction and recovery root scans.

use crate::{core::entry::Error, policy::chain::ReorgExecutor};

/// Upper bound on scoped helper threads per reorg pass to avoid starving I/O.
const MAX_PARALLEL_REORG_THREADS: usize = 4;

#[cfg(test)]
thread_local! {
    static INJECT_PARALLEL_WORKER_PANIC_CHUNK: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Scoped OS-thread parallel executor injected by `runtime::pool` into
/// `policy::chain` for large detached-block compaction and recovery root scans.
#[derive(Clone, Copy, Default)]
pub(crate) struct ScopedReorgExecutor;

impl ReorgExecutor for ScopedReorgExecutor {
    fn filter_map<T: Send, R: Send>(
        &self,
        items: Vec<T>,
        threshold: usize,
        f: impl Fn(T) -> Option<R> + Sync,
    ) -> Result<Vec<R>, Error> {
        #[cfg(test)]
        let panic_chunk = INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(std::cell::Cell::get);
        let workers = if items.len() < threshold {
            1
        } else {
            let base = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .clamp(1, MAX_PARALLEL_REORG_THREADS);
            #[cfg(test)]
            let base = if panic_chunk.is_some() {
                base.max(2)
            } else {
                base
            };
            base
        };
        parallel_filter_map_with_workers(
            items,
            workers,
            #[cfg(test)]
            panic_chunk,
            f,
        )
    }

    fn force_parallel(&self) -> bool {
        #[cfg(test)]
        {
            INJECT_PARALLEL_WORKER_PANIC_CHUNK
                .with(std::cell::Cell::get)
                .is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

pub(crate) fn parallel_filter_map_with_workers<T: Send, R: Send>(
    mut items: Vec<T>,
    workers: usize,
    #[cfg(test)] panic_chunk: Option<usize>,
    f: impl Fn(T) -> Option<R> + Sync,
) -> Result<Vec<R>, Error> {
    if workers <= 1 {
        return Ok(items.into_iter().filter_map(f).collect());
    }
    let chunk_size = items.len().div_ceil(workers);
    let mut chunks = Vec::with_capacity(workers);
    while !items.is_empty() {
        let split = items.len().saturating_sub(chunk_size);
        chunks.push(items.split_off(split));
    }
    chunks.reverse();
    let f_ref = &f;
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                scope.spawn(move || {
                    #[cfg(test)]
                    if panic_chunk == Some(chunk_idx) {
                        panic!("injected reorg parallel worker panic in chunk {chunk_idx}");
                    }
                    let _ = chunk_idx;
                    chunk.into_iter().filter_map(f_ref).collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::new();
        let mut failed = false;
        for handle in handles {
            match handle.join() {
                Ok(part) if !failed => out.extend(part),
                Ok(_) => {}
                Err(_) => failed = true,
            }
        }
        if failed {
            Err(Error::Fault("reorg parallel worker panicked"))
        } else {
            Ok(out)
        }
    })
}

#[cfg(test)]
pub(crate) struct ParallelPanicGuard(Option<usize>);

#[cfg(test)]
impl Drop for ParallelPanicGuard {
    fn drop(&mut self) {
        INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(|slot| slot.set(self.0));
    }
}

#[cfg(test)]
pub(in crate::runtime) fn inject_parallel_reorg_worker_panic_for_test(
    chunk: usize,
) -> ParallelPanicGuard {
    let previous = INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(|slot| slot.replace(Some(chunk)));
    ParallelPanicGuard(previous)
}

#[cfg(test)]
#[path = "../../tests/authority/reorg_executor.rs"]
mod tests;
