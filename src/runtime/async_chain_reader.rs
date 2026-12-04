// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use crate::storage_completion::{self, CompletionReceiver, CompletionSender};
use crate::{CacheError, CacheKey, ChainReadTier, MultiLayerCache, SlabAllocationChain};
use smallvec::{smallvec, SmallVec};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

type ChainView = Option<Arc<SlabAllocationChain>>;
type ChainResult = Result<ChainView, CacheError>;
type ChainRequest = (CacheKey, bool);
type ChainWaiters = SmallVec<[CompletionSender<ChainView>; 1]>;

/// A typed chain read that can be awaited or waited on from a blocking caller.
/// Dropping the completion does not cancel an accepted read.
pub struct ChainReadCompletion {
    state: ChainCompletionState,
}

enum ChainCompletionState {
    Ready(Option<ChainResult>),
    Pending(CompletionReceiver<ChainView>),
}

impl ChainReadCompletion {
    pub fn wait(self) -> ChainResult {
        match self.state {
            ChainCompletionState::Ready(result) => result.unwrap_or(Err(CacheError::Stopped)),
            ChainCompletionState::Pending(receiver) => receiver.wait(),
        }
    }
}

impl Future for ChainReadCompletion {
    type Output = ChainResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.get_mut().state {
            ChainCompletionState::Ready(result) => {
                Poll::Ready(result.take().unwrap_or(Err(CacheError::Stopped)))
            }
            ChainCompletionState::Pending(receiver) => Pin::new(receiver).poll(cx),
        }
    }
}

#[derive(Default)]
struct PendingReads {
    by_request: HashMap<ChainRequest, ChainWaiters>,
    count: usize,
}

/// Runs typed SSD chain reads on a bounded set of dedicated workers.
///
/// Upper-tier reads complete inline. A full queue returns
/// `CacheError::CapacityExceeded` without starting SSD I/O for that submission.
/// Dropping the reader closes admission and drains accepted requests.
/// Cache callbacks running on these workers must return before waiting on
/// another completion from this reader.
pub struct AsyncChainReader {
    cache: MultiLayerCache,
    sender: Option<mpsc::SyncSender<ChainRequest>>,
    pending: Arc<Mutex<PendingReads>>,
    capacity: usize,
    workers: Vec<JoinHandle<()>>,
}

impl AsyncChainReader {
    /// Start a reader with a limit on accepted SSD requests and the number of
    /// worker threads that may process distinct keys concurrently.
    pub fn start(
        cache: MultiLayerCache,
        capacity: usize,
        workers: usize,
    ) -> Result<Self, CacheError> {
        if capacity == 0 || workers == 0 {
            return Err(CacheError::InvalidConfig(
                "chain reader capacity and worker count must be positive".into(),
            ));
        }
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut reader = Self {
            cache,
            sender: Some(sender),
            pending: Arc::default(),
            capacity,
            workers: Vec::new(),
        };
        for _ in 0..workers {
            let cache = reader.cache.clone();
            let receiver = Arc::clone(&receiver);
            let pending = Arc::clone(&reader.pending);
            reader.workers.push(
                thread::Builder::new()
                    .name("matrixcache-chain-read".into())
                    .spawn(move || loop {
                        let request = receiver.lock().expect("chain queue lock poisoned").recv();
                        let Ok(request) = request else { break };
                        complete_chain_read(&cache, &pending, request);
                    })?,
            );
        }
        Ok(reader)
    }

    /// Submit a chain read that leaves an SSD result detached.
    pub fn get_chain(&self, key: &CacheKey) -> Result<ChainReadCompletion, CacheError> {
        self.submit(key, false)
    }

    /// Submit a chain read that can refill DRAM under the cache's SSD policy.
    pub fn get_chain_with_promotion(
        &self,
        key: &CacheKey,
    ) -> Result<ChainReadCompletion, CacheError> {
        self.submit(key, true)
    }

    fn submit(&self, key: &CacheKey, promote: bool) -> Result<ChainReadCompletion, CacheError> {
        {
            let inner = self.cache.inner.read().expect("cache lock poisoned");
            if let ChainReadTier::Complete(value) = inner.chain_read_from_upper_tiers(key)? {
                return Ok(ChainReadCompletion {
                    state: ChainCompletionState::Ready(Some(Ok(value))),
                });
            }
        }
        let sender = self.sender.as_ref().ok_or(CacheError::Stopped)?;
        let mut pending = self.pending.lock().expect("chain reads lock poisoned");
        if pending.count == self.capacity {
            return Err(CacheError::CapacityExceeded);
        }
        let request = (key.clone(), promote);
        let (complete, receiver) = storage_completion::channel();
        if let Some(waiters) = pending.by_request.get_mut(&request) {
            waiters.push(complete);
        } else {
            sender
                .try_send(request.clone())
                .map_err(|error| match error {
                    mpsc::TrySendError::Full(_) => CacheError::CapacityExceeded,
                    mpsc::TrySendError::Disconnected(_) => CacheError::Stopped,
                })?;
            pending.by_request.insert(request, smallvec![complete]);
        }
        pending.count += 1;
        Ok(ChainReadCompletion {
            state: ChainCompletionState::Pending(receiver),
        })
    }
}

fn complete_chain_read(
    cache: &MultiLayerCache,
    pending: &Mutex<PendingReads>,
    request: ChainRequest,
) {
    let (key, promote) = &request;
    // Keep the reconstructed view alive for the accepted same-key requests.
    let _fill = cache.chain_fills.join(key);
    let read = || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if *promote {
                cache.get_chain_with_promotion(key)
            } else {
                cache.get_chain(key)
            }
        }))
        .unwrap_or(Err(CacheError::Stopped))
    };
    let first = read();
    let waiters = pending
        .lock()
        .expect("chain reads lock poisoned")
        .by_request
        .remove(&request)
        .expect("queued chain read has waiters");
    let results = std::iter::once(first).chain(std::iter::repeat_with(read));
    for (waiter, result) in waiters.into_iter().zip(results) {
        pending.lock().expect("chain reads lock poisoned").count -= 1;
        // A caller-provided waker must not strand the remaining requests.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waiter.send(result)));
    }
}

impl Drop for AsyncChainReader {
    fn drop(&mut self) {
        self.sender.take();
        for worker in self.workers.drain(..) {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CacheOptions, CacheTier, SlabArena, SlabSizeClasses};
    use std::task::Waker;

    #[test]
    fn async_chain_reads_are_bounded_and_share_one_view() {
        let disk = tempfile::tempdir().unwrap();
        let cache = MultiLayerCache::with_options(
            CacheOptions::new(256, 0, 4096).with_ssd_paths([disk.path().to_path_buf()]),
        );
        let capacity = SlabSizeClasses::SLAB_BYTES;
        let arena = Arc::new(SlabArena::new(capacity));
        let classes = SlabSizeClasses::from_sizes([72]).unwrap();
        let pool = arena.add_pool("chains", capacity, classes).unwrap();
        cache
            .set_memory_slab_pool(Arc::clone(&arena), pool)
            .unwrap();
        let key = CacheKey::string(0, "async-chain");
        let chain = arena.allocate_chain(pool, 64, b"parent").unwrap();
        assert!(cache
            .put_spillable_memory_chain(key.clone(), chain)
            .unwrap());
        cache.set_capacity_for_tier(CacheTier::Memory, 0);
        cache.set_capacity_for_tier(CacheTier::Memory, 256);
        cache.set_ssd_promotion_min_hits(2);

        let reader = AsyncChainReader::start(cache.clone(), 2, 1).unwrap();
        let fill = cache.chain_fills.join(&key);
        let gate = fill.turn.read.lock().unwrap();
        let mut first = reader.get_chain_with_promotion(&key).unwrap();
        let second = reader.get_chain_with_promotion(&key).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut first).poll(&mut cx).is_pending());
        assert!(matches!(
            reader.get_chain_with_promotion(&key),
            Err(CacheError::CapacityExceeded)
        ));
        drop(gate);
        drop(fill);
        let first = first.wait().unwrap().unwrap();
        drop(reader);
        let second = second.wait().unwrap().unwrap();
        assert_eq!(first.parent().as_slice(), b"parent");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&second, &cache.get_memory_chain(&key).unwrap()));
        assert!(cache.chain_fills.keys.lock().unwrap().is_empty());

        let reader = AsyncChainReader::start(cache.clone(), 1, 1).unwrap();
        let mut inline = reader.get_chain(&key).unwrap();
        assert!(matches!(
            Pin::new(&mut inline).poll(&mut cx),
            Poll::Ready(Ok(Some(value))) if Arc::ptr_eq(&value, &second)
        ));
    }
}
