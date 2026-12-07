use alloc::{collections::VecDeque, sync::Arc};
use hashbrown::HashSet;
use spin::Mutex;

use rsnano_core::{
    utils::{ContainerInfo, ContainerInfoProvider},
    BlockHash,
};
use rsnano_stats::{DetailType, StatType, Stats};

use super::{VoteCache, VoteProcessorConfig, VoteProcessorQueue};

pub struct VoteCacheProcessor {
    state: Arc<Mutex<State>>,
    pending_count: core::sync::atomic::AtomicUsize,
    stats: Arc<Stats>,
    vote_cache: Arc<Mutex<VoteCache>>,
    vote_queue: Arc<VoteProcessorQueue>,
    config: VoteProcessorConfig,
}

impl VoteCacheProcessor {
    pub fn new(
        stats: Arc<Stats>,
        vote_cache: Arc<Mutex<VoteCache>>,
        vote_queue: Arc<VoteProcessorQueue>,
        config: VoteProcessorConfig,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                stopped: false,
                triggered: VecDeque::new(),
            })),
            pending_count: core::sync::atomic::AtomicUsize::new(0),
            stats,
            vote_queue,
            vote_cache,
            config,
        }
    }

    pub fn start(&self) {
        self.state.lock().stopped = false;
    }

    #[inline]
    pub fn is_empty_relaxed(&self) -> bool {
        self.pending_count.load(core::sync::atomic::Ordering::Relaxed) == 0
    }

    pub fn run_once(&self) -> bool {
        const MAX_TRIGGER_BATCH: usize = 64;
        if self.is_empty_relaxed() {
            return false;
        }
        let triggered: VecDeque<BlockHash> = {
            let Some(mut state) = self.state.try_lock() else {
                return false;
            };
            if state.stopped || state.triggered.is_empty() {
                self.pending_count
                    .store(0, core::sync::atomic::Ordering::Relaxed);
                return false;
            }
            let n = state.triggered.len().min(MAX_TRIGGER_BATCH);
            let chunk: VecDeque<BlockHash> = state.triggered.drain(..n).collect();
            self.pending_count
                .store(state.triggered.len(), core::sync::atomic::Ordering::Release);
            chunk
        };

        let hashes: HashSet<BlockHash> = triggered.into_iter().collect();

        self.stats.add(
            StatType::VoteCacheProcessor,
            DetailType::Processed,
            hashes.len() as u64,
        );

        let on_hart0 = kernel_common::uart::current_hart_id() == 0;
        for hash in hashes {
            let cached = self.vote_cache.lock().find(&hash);
            if !cached.is_empty() {
                self.vote_queue.enqueue_cached_batch(&cached, hash);
            }
            if on_hart0 {
                let now = kernel_common::clint::mtime();
                kernel_common::watchdog::heartbeat_hart0(now);
            }
        }
        true
    }

    pub fn stop(&self) {
        self.state.lock().stopped = true;
    }

    pub fn trigger(&self, hash: BlockHash) {
        {
            let mut state = self.state.lock();
            if state.triggered.len() > self.config.max_triggered {
                state.triggered.pop_front();
                self.stats
                    .inc(StatType::VoteCacheProcessor, DetailType::Overfill);
            }
            state.triggered.push_back(hash);
            self.pending_count
                .store(state.triggered.len(), core::sync::atomic::Ordering::Release);
        }
        self.stats
            .inc(StatType::VoteCacheProcessor, DetailType::Triggered);
    }

    pub fn len(&self) -> usize {
        self.state.lock().triggered.len()
    }
}

impl ContainerInfoProvider for VoteCacheProcessor {
    fn container_info(&self) -> ContainerInfo {
        #[cfg(test)]
        let len = self.len();
        #[cfg(not(test))]
        let len = self.state.try_lock().map(|g| g.triggered.len()).unwrap_or(0);
        [("triggered", len, core::mem::size_of::<BlockHash>())].into()
    }
}

struct State {
    stopped: bool,
    triggered: VecDeque<BlockHash>,
}
