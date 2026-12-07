use alloc::sync::Arc;

use rsnano_network::Channel;
use rsnano_stats::{DetailType, StatType, Stats};

use super::channel_waiter::ChannelWaiter;
use crate::bootstrap::{state::BootstrapState, AscPullQuerySpec, BootstrapPromise, PollResult};
use rsnano_nullable_clock::Timestamp;

pub(super) struct DependencyRequester {
    state: DependencyState,
    stats: Arc<Stats>,
    channel_waiter: ChannelWaiter,
}

enum DependencyState {
    Initial,
    WaitChannel,
    WaitBlocking(Arc<Channel>),
}

impl DependencyRequester {
    pub(super) fn new(stats: Arc<Stats>, channel_waiter: ChannelWaiter) -> Self {
        Self {
            state: DependencyState::Initial,
            stats,
            channel_waiter,
        }
    }

    pub(super) fn poll_step(
        &mut self,
        state_mutex: &spin::Mutex<BootstrapState>,
        now: Timestamp,
    ) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                DependencyState::Initial => {
                    #[cfg(not(test))]
                    if state_mutex.lock().candidate_accounts.blocking_unknown_len() == 0 {
                        return PollResult::Wait;
                    }
                    self.stats
                        .inc(StatType::Bootstrap, DetailType::LoopDependencies);
                    self.state = DependencyState::WaitChannel;
                }
                DependencyState::WaitChannel => {
                    match self.channel_waiter.poll_unlocked(state_mutex, now) {
                        PollResult::Wait => return PollResult::Wait,
                        PollResult::Progress => continue,
                        PollResult::Finished(channel) => {
                            self.state = DependencyState::WaitBlocking(channel);
                        }
                    }
                }
                DependencyState::WaitBlocking(ref channel) => {
                    let mut state = state_mutex.lock();
                    if let Some(spec) = state.next_blocking_query(channel, now) {
                        self.stats
                            .inc(StatType::BootstrapNext, DetailType::NextBlocking);
                        self.state = DependencyState::Initial;
                        return PollResult::Finished(spec);
                    } else {
                        #[cfg(not(test))]
                        if !channel.is_alive() {
                            state.scoring.request_finished(channel.channel_id());
                            self.state = DependencyState::Initial;
                        }
                        return PollResult::Wait;
                    }
                }
            }
        }
    }
}

impl BootstrapPromise<AscPullQuerySpec> for DependencyRequester {
    fn poll(&mut self, state: &mut BootstrapState, now: Timestamp) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                DependencyState::Initial => {
                    #[cfg(not(test))]
                    if state.candidate_accounts.blocking_unknown_len() == 0 {
                        return PollResult::Wait;
                    }
                    self.stats
                        .inc(StatType::Bootstrap, DetailType::LoopDependencies);
                    self.state = DependencyState::WaitChannel;
                }
                DependencyState::WaitChannel => match self.channel_waiter.poll(state, now) {
                    PollResult::Wait => return PollResult::Wait,
                    PollResult::Progress => continue,
                    PollResult::Finished(channel) => {
                        self.state = DependencyState::WaitBlocking(channel);
                    }
                },
                DependencyState::WaitBlocking(ref channel) => {
                    if let Some(spec) = state.next_blocking_query(channel, now) {
                        self.stats
                            .inc(StatType::BootstrapNext, DetailType::NextBlocking);
                        self.state = DependencyState::Initial;
                        return PollResult::Finished(spec);
                    } else {
                        #[cfg(not(test))]
                        if !channel.is_alive() {
                            state.scoring.request_finished(channel.channel_id());
                            self.state = DependencyState::Initial;
                        }
                        return PollResult::Wait;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::progress;
    use rsnano_core::{Account, BlockHash};
    use rsnano_network::{token_bucket::TokenBucket, Network};
    use rsnano_core::utils::FairRwLock as RwLock;
    use spin::Mutex;

    #[test]
    fn happy_path() {
        let network = test_network();
        network.write().add_test_channel();
        let mut requester = create_test_requester(network);
        let mut state = BootstrapState::default();

        let account = Account::from(1);
        let dependency = BlockHash::from(2);
        state.candidate_accounts.priority_up(&account);
        state
            .candidate_accounts
            .block(account, dependency, Timestamp::new_test_instance());

        let result = progress(&mut requester, &mut state);

        let PollResult::Finished(spec) = result else {
            panic!("poll did not finish");
        };

        assert_eq!(spec.hash, dependency);
    }

    #[test]
    fn wait_channel() {
        let network = test_network();
        let mut requester = create_test_requester(network.clone());
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        let result = progress(&mut requester, &mut state);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, DependencyState::WaitChannel));

        network.write().add_test_channel();
        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, DependencyState::WaitBlocking(_)));
    }

    #[test]
    fn wait_dependency() {
        let network = test_network();
        network.write().add_test_channel();
        let mut requester = create_test_requester(network);
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        let result = progress(&mut requester, &mut state);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, DependencyState::WaitBlocking(_)));

        let account = Account::from(1);
        let dependency = BlockHash::from(2);
        state.candidate_accounts.priority_up(&account);
        state
            .candidate_accounts
            .block(account, dependency, Timestamp::new_test_instance());

        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Finished(_)));
        assert!(matches!(requester.state, DependencyState::Initial));
    }

    fn create_test_requester(network: Arc<RwLock<Network>>) -> DependencyRequester {
        let stats = Arc::new(Stats::default());
        let limiter = Arc::new(Mutex::new(TokenBucket::new(1024)));
        let channel_waiter = ChannelWaiter::new(network, limiter, 1024);
        DependencyRequester::new(stats, channel_waiter)
    }

    fn test_network() -> Arc<RwLock<Network>> {
        Arc::new(RwLock::new(Network::new_test_instance()))
    }
}
