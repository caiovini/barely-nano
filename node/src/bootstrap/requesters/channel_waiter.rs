use crate::bootstrap::{BootstrapPromise, PollResult, state::BootstrapState};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use rsnano_network::{Channel, ChannelId, Network, token_bucket::TokenBucket};
use rsnano_nullable_clock::Timestamp;
use rsnano_stats::StatsCollection;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;

/// Waits until a channel becomes available
#[derive(Clone)]
pub(super) struct ChannelWaiter {
    network: Arc<RwLock<Network>>,
    state: ChannelWaitState,
    limiter: Arc<Mutex<TokenBucket>>,
    max_requests: usize,
    stats: Arc<ChannelWaiterStats>,
}

#[derive(Clone)]
enum ChannelWaitState {
    Initial,
    WaitRunningQueries,
    WaitLimiter,
    WaitChannel,
}

impl ChannelWaiter {
    pub fn new(
        network: Arc<RwLock<Network>>,
        limiter: Arc<Mutex<TokenBucket>>,
        max_requests: usize,
    ) -> Self {
        Self {
            network,
            state: ChannelWaitState::Initial,
            limiter,
            max_requests,
            stats: Arc::new(Default::default()),
        }
    }

    pub fn stats(&self) -> Arc<ChannelWaiterStats> {
        self.stats.clone()
    }

    #[allow(dead_code)]
    fn candidate_channels(network: &Network) -> Vec<ChannelId> {
        network
            .available_channels()
            .into_iter()
            .map(|c| c.channel_id())
            .collect()
    }

    /// Polls for an available bootstrap channel while reading `Network::available_channels()`
    /// outside `BootstrapState`, preventing nested `BootstrapState -> Network -> WriteQueue`
    /// spinlock contention with `MessageProcessor`.
    pub(crate) fn poll_unlocked(
        &mut self,
        state_mutex: &Mutex<BootstrapState>,
        now: Timestamp,
    ) -> PollResult<Arc<Channel>> {
        loop {
            match self.state {
                ChannelWaitState::Initial => {
                    self.state = ChannelWaitState::WaitRunningQueries;
                }
                ChannelWaitState::WaitRunningQueries => {
                    let has_room = state_mutex.lock().running_queries.len() < self.max_requests;
                    if has_room {
                        self.state = ChannelWaitState::WaitLimiter;
                    } else {
                        self.stats.queries_overfill.fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                ChannelWaitState::WaitLimiter => {
                    if self.limiter.lock().try_consume(1, now) {
                        self.state = ChannelWaitState::WaitChannel;
                    } else {
                        self.stats.rate_limit.fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                ChannelWaitState::WaitChannel => {
                    let candidates: Vec<Arc<Channel>> = self.network.read().available_channels();
                    if candidates.is_empty() {
                        self.stats.no_candidate.fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                    let channel_ids: Vec<ChannelId> =
                        candidates.iter().map(|c| c.channel_id()).collect();
                    let chosen_id = state_mutex.lock().scoring.channel(channel_ids);
                    if let Some(channel_id) = chosen_id {
                        if let Some(ch) =
                            candidates.into_iter().find(|c| c.channel_id() == channel_id)
                        {
                            self.state = ChannelWaitState::Initial;
                            return PollResult::Finished(ch);
                        }
                        state_mutex.lock().scoring.request_finished(channel_id);
                    }
                    self.stats.no_candidate.fetch_add(1, Ordering::Relaxed);
                    return PollResult::Wait;
                }
            }
        }
    }
}

impl BootstrapPromise<Arc<Channel>> for ChannelWaiter {
    fn poll(
        &mut self,
        boot_state: &mut BootstrapState,
        now: Timestamp,
    ) -> PollResult<Arc<Channel>> {
        loop {
            match self.state {
                ChannelWaitState::Initial => {
                    self.state = ChannelWaitState::WaitRunningQueries;
                }
                ChannelWaitState::WaitRunningQueries => {
                    // Limit the number of in-flight requests
                    if boot_state.running_queries.len() < self.max_requests {
                        self.state = ChannelWaitState::WaitLimiter;
                    } else {
                        self.stats.queries_overfill.fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                ChannelWaitState::WaitLimiter => {
                    // Wait until more requests can be sent
                    if self.limiter.lock().try_consume(1, now) {
                        self.state = ChannelWaitState::WaitChannel;
                    } else {
                        self.stats.rate_limit.fetch_add(1, Ordering::Relaxed);
                        return PollResult::Wait;
                    }
                }
                ChannelWaitState::WaitChannel => {
                    // Wait until a channel is available
                    let network = self.network.read();
                    let channel_ids = Self::candidate_channels(&network);

                    if let Some(channel_id) = boot_state.scoring.channel(channel_ids) {
                        if let Some(channel) = network.get(channel_id) {
                            self.state = ChannelWaitState::Initial;
                            return PollResult::Finished(channel.clone());
                        }
                    }
                    self.stats.no_candidate.fetch_add(1, Ordering::Relaxed);
                    return PollResult::Wait;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ChannelWaiterStats {
    pub queries_overfill: AtomicU64,
    pub rate_limit: AtomicU64,
    pub no_candidate: AtomicU64,
}

impl ChannelWaiterStats {
    pub fn collect_stats(&self, stat_name: &'static str, result: &mut StatsCollection) {
        result.insert(
            stat_name,
            "queries_overfill",
            self.queries_overfill.load(Ordering::Relaxed),
        );
        result.insert(
            stat_name,
            "rate_limit",
            self.rate_limit.load(Ordering::Relaxed),
        );
        result.insert(
            stat_name,
            "no_candidate",
            self.no_candidate.load(Ordering::Relaxed),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::state::RunningQuery;

    #[test]
    fn initial_state() {
        let network = test_network();
        let limiter = Arc::new(Mutex::new(TokenBucket::new(TEST_RATE_LIMIT)));
        let waiter = ChannelWaiter::new(network, limiter, MAX_TEST_REQUESTS);
        assert!(matches!(waiter.state, ChannelWaitState::Initial));
    }

    #[test]
    fn happy_path_no_waiting() {
        let network = test_network();
        let channel = network.write().add_test_channel();
        let limiter = Arc::new(Mutex::new(TokenBucket::new(TEST_RATE_LIMIT)));
        let mut waiter = ChannelWaiter::new(network, limiter, MAX_TEST_REQUESTS);
        let mut state = BootstrapState::default();

        let found = loop {
            let now = Timestamp::new_test_instance();
            match waiter.poll(&mut state, now) {
                PollResult::Progress => {}
                PollResult::Wait => {
                    panic!("Should never wait")
                }
                PollResult::Finished(c) => break c,
            }
        };

        assert_eq!(channel.channel_id(), found.channel_id());
    }

    #[test]
    fn wait_for_running_queries() {
        let network = test_network();
        let limiter = Arc::new(Mutex::new(TokenBucket::new(TEST_RATE_LIMIT)));
        let mut waiter = ChannelWaiter::new(network, limiter, 1);
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        state
            .running_queries
            .insert(RunningQuery::new_test_instance());

        assert!(matches!(waiter.poll(&mut state, now), PollResult::Wait));
        assert!(matches!(waiter.state, ChannelWaitState::WaitRunningQueries));

        assert!(matches!(waiter.poll(&mut state, now), PollResult::Wait));

        state.running_queries.clear();
        assert!(matches!(waiter.poll(&mut state, now), PollResult::Wait));
        assert!(matches!(waiter.state, ChannelWaitState::WaitChannel));
    }

    #[test]
    fn wait_for_limiter() {
        let network = test_network();
        let limiter = Arc::new(Mutex::new(TokenBucket::new(TEST_RATE_LIMIT)));
        let now = Timestamp::new_test_instance();
        limiter.lock().try_consume(TEST_RATE_LIMIT, now);
        let mut waiter = ChannelWaiter::new(network, limiter.clone(), MAX_TEST_REQUESTS);
        let mut state = BootstrapState::default();

        let result = waiter.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(waiter.state, ChannelWaitState::WaitLimiter));

        let result = waiter.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));

        limiter.lock().reset();
        let result = waiter.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(waiter.state, ChannelWaitState::WaitChannel));
    }

    #[test]
    fn wait_scoring() {
        let network = test_network();
        let limiter = Arc::new(Mutex::new(TokenBucket::new(TEST_RATE_LIMIT)));
        let mut waiter = ChannelWaiter::new(network, limiter, MAX_TEST_REQUESTS);
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        let result = waiter.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(waiter.state, ChannelWaitState::WaitChannel));

        let result = waiter.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
    }

    const TEST_RATE_LIMIT: usize = 4;
    const MAX_TEST_REQUESTS: usize = 3;

    fn test_network() -> Arc<RwLock<Network>> {
        Arc::new(RwLock::new(Network::new_test_instance()))
    }
}
