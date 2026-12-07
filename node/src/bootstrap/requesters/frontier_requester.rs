use alloc::sync::Arc;

use rsnano_core::{Account, BlockHash};
use rsnano_messages::{AscPullReqType, FrontiersReqPayload};
use rsnano_network::{token_bucket::TokenBucket, Channel};
use rsnano_nullable_clock::{SteadyClock, Timestamp};
use rsnano_stats::{DetailType, StatType, Stats};

use super::channel_waiter::ChannelWaiter;
use crate::bootstrap::{state::BootstrapState, AscPullQuerySpec, BootstrapPromise, PollResult};

/// Creates frontier requests as specified by the frontier scanner
pub(crate) struct FrontierRequester {
    state: FrontierState,
    stats: Arc<Stats>,
    clock: Arc<SteadyClock>,
    frontiers_limiter: TokenBucket,
    channel_waiter: ChannelWaiter,
}

enum FrontierState {
    Initial,
    WaitLimiter,
    WaitAckProcessor,
    WaitChannel,
    WaitFrontier(Arc<Channel>),
}

impl FrontierRequester {
    pub(crate) fn new(
        stats: Arc<Stats>,
        clock: Arc<SteadyClock>,
        rate_limit: usize,
        channel_waiter: ChannelWaiter,
    ) -> Self {
        Self {
            state: FrontierState::Initial,
            stats,
            clock,
            frontiers_limiter: TokenBucket::new(rate_limit),
            channel_waiter,
        }
    }

    fn create_query_spec(channel: &Arc<Channel>, start: Account) -> AscPullQuerySpec {
        let request = Self::request_frontiers(start);
        AscPullQuerySpec {
            channel: channel.clone(),
            req_type: request,
            account: Account::zero(),
            hash: BlockHash::zero(),
            cooldown_account: false,
        }
    }

    fn request_frontiers(start: Account) -> AscPullReqType {
        AscPullReqType::Frontiers(FrontiersReqPayload {
            start,
            count: FrontiersReqPayload::MAX_FRONTIERS,
        })
    }

    pub(crate) fn poll_step(
        &mut self,
        state_mutex: &spin::Mutex<BootstrapState>,
        now: Timestamp,
    ) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                FrontierState::Initial => {
                    self.stats
                        .inc(StatType::Bootstrap, DetailType::LoopFrontiers);
                    self.state = FrontierState::WaitAckProcessor;
                }
                FrontierState::WaitAckProcessor => {
                    let can_proceed = {
                        let boot_state = state_mutex.lock();
                        #[cfg(not(test))]
                        let should_pause_for_dependencies =
                            boot_state.candidate_accounts.priority_len() >= 512;
                        #[cfg(test)]
                        let should_pause_for_dependencies = false;
                        !boot_state.frontier_ack_processor_busy && !should_pause_for_dependencies
                    };
                    if can_proceed {
                        self.state = FrontierState::WaitLimiter;
                    } else {
                        self.stats
                            .inc(StatType::BootstrapFrontierScan, DetailType::WaitAckProcessor);
                        return PollResult::Wait;
                    }
                }
                FrontierState::WaitLimiter => {
                    if self.frontiers_limiter.try_consume(1, now) {
                        self.state = FrontierState::WaitChannel;
                    } else {
                        self.stats
                            .inc(StatType::BootstrapFrontierScan, DetailType::WaitLimiter);
                        return PollResult::Wait;
                    }
                }
                FrontierState::WaitChannel => {
                    match self.channel_waiter.poll_unlocked(state_mutex, now) {
                        PollResult::Wait => {
                            self.stats
                                .inc(StatType::BootstrapFrontierScan, DetailType::WaitChannel);
                            return PollResult::Wait;
                        }
                        PollResult::Progress => continue,
                        PollResult::Finished(channel) => {
                            self.state = FrontierState::WaitFrontier(channel);
                        }
                    }
                }
                FrontierState::WaitFrontier(ref channel) => {
                    let now = self.clock.now();
                    let mut boot_state = state_mutex.lock();
                    let start = boot_state.frontier_scan.next(now);
                    if !start.is_zero() {
                        self.stats
                            .inc(StatType::BootstrapNext, DetailType::NextFrontier);
                        let spec = Self::create_query_spec(channel, start);
                        self.state = FrontierState::Initial;
                        return PollResult::Finished(spec);
                    } else {
                        self.stats
                            .inc(StatType::BootstrapFrontierScan, DetailType::NextNone);
                        #[cfg(not(test))]
                        if !channel.is_alive() {
                            boot_state.scoring.request_finished(channel.channel_id());
                            self.state = FrontierState::Initial;
                        }
                        return PollResult::Wait;
                    }
                }
            }
        }
    }
}

impl BootstrapPromise<AscPullQuerySpec> for FrontierRequester {
    fn poll(
        &mut self,
        boot_state: &mut BootstrapState,
        now: Timestamp,
    ) -> PollResult<AscPullQuerySpec> {
        loop {
            match self.state {
                FrontierState::Initial => {
                    self.stats
                        .inc(StatType::Bootstrap, DetailType::LoopFrontiers);
                    self.state = FrontierState::WaitAckProcessor;
                }
                FrontierState::WaitAckProcessor => {
                    // Only pause the frontier scan while there is plenty of runnable priority
                    // work. When `priorities` is starved (blocked accounts waiting on
                    // dependencies), the scan is the only source of new work, so pausing it on
                    // `blocked_len` alone stalls bootstrap (observed: prio=5, blk=41k, 0 bps).
                    #[cfg(not(test))]
                    let should_pause_for_dependencies =
                        boot_state.candidate_accounts.priority_len() >= 512;
                    #[cfg(test)]
                    let should_pause_for_dependencies = false;

                    if !boot_state.frontier_ack_processor_busy && !should_pause_for_dependencies {
                        self.state = FrontierState::WaitLimiter;
                    } else {
                        self.stats.inc(StatType::BootstrapFrontierScan, DetailType::WaitAckProcessor);
                        return PollResult::Wait;
                    }
                }
                FrontierState::WaitLimiter => {
                    if self.frontiers_limiter.try_consume(1, now) {
                        self.state = FrontierState::WaitChannel;
                    } else {
                        self.stats.inc(StatType::BootstrapFrontierScan, DetailType::WaitLimiter);
                        return PollResult::Wait;
                    }
                }
                FrontierState::WaitChannel => match self.channel_waiter.poll(boot_state, now) {
                    PollResult::Wait => {
                        self.stats.inc(StatType::BootstrapFrontierScan, DetailType::WaitChannel);
                        return PollResult::Wait;
                    }
                    PollResult::Progress => continue,
                    PollResult::Finished(channel) => {
                        self.state = FrontierState::WaitFrontier(channel);
                    }
                },
                FrontierState::WaitFrontier(ref channel) => {
                    let now = self.clock.now();
                    let start = boot_state.frontier_scan.next(now);
                    if !start.is_zero() {
                        self.stats
                            .inc(StatType::BootstrapNext, DetailType::NextFrontier);
                        let spec = Self::create_query_spec(channel, start);
                        self.state = FrontierState::Initial;
                        return PollResult::Finished(spec);
                    } else {
                        self.stats
                            .inc(StatType::BootstrapFrontierScan, DetailType::NextNone);
                        #[cfg(not(test))]
                        if !channel.is_alive() {
                            boot_state.scoring.request_finished(channel.channel_id());
                            self.state = FrontierState::Initial;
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
    use crate::bootstrap::{progress, state::FrontierScan};
    use rsnano_network::Network;
    use rsnano_core::utils::FairRwLock as RwLock;
    use spin::Mutex;

    #[test]
    fn happy_path() {
        let (mut requester, network) = create_test_requester();
        let mut state = BootstrapState::default();
        network.write().add_test_channel();

        let PollResult::Finished(result) = progress(&mut requester, &mut state) else {
            panic!("promise did not finish!")
        };

        assert!(matches!(result.req_type, AscPullReqType::Frontiers(_)));
    }


    #[test]
    fn wait_limiter() {
        let (mut requester, _) = create_test_requester();
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        // Should wait because rate limit reached
        requester
            .frontiers_limiter
            .try_consume(TEST_RATE_LIMIT, now);

        let result = progress(&mut requester, &mut state);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, FrontierState::WaitLimiter));

        // Running again continues waiting
        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));

        // Continue when the limiter is emptied
        requester.frontiers_limiter.reset();
        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, FrontierState::WaitChannel));
    }

    #[test]
    fn wait_channel() {
        let (mut requester, network) = create_test_requester();
        let mut state = BootstrapState::default();
        let now = Timestamp::new_test_instance();

        let result = progress(&mut requester, &mut state);
        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, FrontierState::WaitChannel));

        // Running again continues waiting
        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Wait));

        network.write().add_test_channel();
        let result = requester.poll(&mut state, now);
        assert!(matches!(result, PollResult::Finished(_)));
    }

    #[test]
    fn finish_request() {
        let (mut requester, network) = create_test_requester();
        let mut state = BootstrapState::default();
        network.write().add_test_channel();

        let PollResult::Finished(spec) = progress(&mut requester, &mut state) else {
            panic!("did not finish");
        };

        let AscPullReqType::Frontiers(frontiers) = spec.req_type else {
            panic!("not a frontier request");
        };

        assert_eq!(frontiers.start, Account::from(1));
        assert!(matches!(requester.state, FrontierState::Initial));
    }

    #[test]
    fn wait_when_frontier_scan_rate_limited() {
        let (mut requester, network) = create_test_requester();
        let mut state = BootstrapState::default();
        network.write().add_test_channel();
        state.frontier_scan = FrontierScan::new_test_instance_blocked();

        let result = progress(&mut requester, &mut state);

        assert!(matches!(result, PollResult::Wait));
        assert!(matches!(requester.state, FrontierState::WaitFrontier(_)));
    }

    // Test helpers:

    const TEST_RATE_LIMIT: usize = 1000;

    fn create_test_requester() -> (FrontierRequester, Arc<RwLock<Network>>) {
        let stats = Arc::new(Stats::default());
        let network = Arc::new(RwLock::new(Network::new_test_instance()));
        let limiter = Arc::new(Mutex::new(TokenBucket::new(1024)));
        let waiter = ChannelWaiter::new(network.clone(), limiter, 1024);
        let clock = Arc::new(SteadyClock::new_null());
        let requester = FrontierRequester::new(stats.clone(), clock, TEST_RATE_LIMIT, waiter);
        (requester, network)
    }
}
