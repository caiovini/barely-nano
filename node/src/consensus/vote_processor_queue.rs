use crate::utils::Condvar;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use spin::{ Mutex };
// // // // // // // use std::{    collections::VecDeque, mem::size_of, sync::Condvar    }; // TODO: fix this

use strum::{EnumCount, IntoEnumIterator};

use rsnano_core::{
    utils::{ContainerInfo, ContainerInfoProvider, FairQueue, FairQueueInfo},
    BlockHash, Vote, VoteSource,
};
use rsnano_network::{Channel, ChannelId, DeadChannelCleanupStep};
use rsnano_stats::{DetailType, StatType, Stats};

use super::{RepTier, RepTiers, RepTiersConsumer, VoteProcessorConfig};

pub struct VoteProcessorQueue {
    pub(crate) data: Mutex<VoteProcessorQueueData>,
    pub(crate) pending_count: core::sync::atomic::AtomicUsize,
    condition: Condvar,
    pub config: VoteProcessorConfig,
    stats: Arc<Stats>,
}

impl VoteProcessorQueue {
    pub fn new(config: VoteProcessorConfig, stats: Arc<Stats>) -> Self {
        let conf = config.clone();
        Self {
            data: Mutex::new(VoteProcessorQueueData {
                stopped: false,
                rep_tiers: Default::default(),
                queue: FairQueue::new(
                    move |(tier, channel)| {
                        let max_size = match tier {
                            RepTier::Tier1 | RepTier::Tier2 | RepTier::Tier3 => conf.max_pr_queue,
                            RepTier::None => conf.max_non_pr_queue,
                        };
                        if *channel == ChannelId::LOOPBACK {
                            // allow more votes for LOOPBACK, which comes from the vote cache!
                            max_size * 10
                        } else {
                            max_size
                        }
                    },
                    move |(tier, _)| match tier {
                        RepTier::Tier3 => conf.pr_priority * conf.pr_priority * conf.pr_priority,
                        RepTier::Tier2 => conf.pr_priority * conf.pr_priority,
                        RepTier::Tier1 => conf.pr_priority,
                        RepTier::None => 1,
                    },
                ),
            }),
            pending_count: core::sync::atomic::AtomicUsize::new(0),
            condition: Condvar::new(),
            config,
            stats,
        }
    }

    #[inline]
    pub fn is_empty_relaxed(&self) -> bool {
        self.pending_count.load(core::sync::atomic::Ordering::Relaxed) == 0
    }

    pub fn len(&self) -> usize {
        self.data.lock().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.lock().queue.is_empty()
    }

    /// Queue vote for processing. @returns true if the vote was queued
    pub fn enqueue(
        &self,
        vote: Arc<Vote>,
        channel: Option<Arc<Channel>>,
        source: VoteSource,
        filter: Option<BlockHash>,
    ) -> bool {
        let channel_id = match &channel {
            Some(channel) => channel.channel_id(),
            None => ChannelId::LOOPBACK,
        };

        let tier;
        let added = {
            let mut guard = self.data.lock();
            tier = guard.rep_tiers.tier(&vote.voter);
            let res = guard
                .queue
                .push((tier, channel_id), (vote, source, channel, filter));
            if res {
                self.pending_count.store(guard.queue.len(), core::sync::atomic::Ordering::Release);
            }
            res
        };

        if added {
            self.stats.inc(StatType::VoteProcessor, DetailType::Process);
            self.stats.inc(StatType::VoteProcessorTier, tier.into());
            self.condition.notify_one();
        } else {
            self.stats
                .inc(StatType::VoteProcessor, DetailType::Overfill);
            self.stats.inc(StatType::VoteProcessorOverfill, tier.into());
        }

        added
    }

    /// Enqueues a batch of cached votes for a single triggered election hash under one
    /// `self.data.lock()` acquisition, avoiding per-vote spinlock contention on Hart 0.
    pub fn enqueue_cached_batch(&self, votes: &[Arc<Vote>], hash: BlockHash) -> usize {
        if votes.is_empty() {
            return 0;
        }
        let mut tier_added = [0u64; RepTier::COUNT];
        let mut tier_overfill = [0u64; RepTier::COUNT];
        let mut added_count = 0usize;
        {
            let mut guard = self.data.lock();
            for vote in votes {
                let tier = guard.rep_tiers.tier(&vote.voter);
                if guard.queue.push(
                    (tier, ChannelId::LOOPBACK),
                    (Arc::clone(vote), VoteSource::Cache, None, Some(hash)),
                ) {
                    added_count += 1;
                    tier_added[tier as usize] += 1;
                } else {
                    tier_overfill[tier as usize] += 1;
                }
            }
            if added_count > 0 {
                self.pending_count
                    .store(guard.queue.len(), core::sync::atomic::Ordering::Release);
            }
        }

        if added_count > 0 {
            self.stats.add(
                StatType::VoteProcessor,
                DetailType::Process,
                added_count as u64,
            );
            for tier in RepTier::iter() {
                let n = tier_added[tier as usize];
                if n > 0 {
                    self.stats.add(StatType::VoteProcessorTier, tier.into(), n);
                }
            }
            self.condition.notify_one();
        }
        let overfilled = votes.len() - added_count;
        if overfilled > 0 {
            self.stats.add(
                StatType::VoteProcessor,
                DetailType::Overfill,
                overfilled as u64,
            );
            for tier in RepTier::iter() {
                let n = tier_overfill[tier as usize];
                if n > 0 {
                    self.stats
                        .add(StatType::VoteProcessorOverfill, tier.into(), n);
                }
            }
        }
        added_count
    }

    pub(crate) fn wait_for_votes(
        &self,
        max_batch_size: usize,
    ) -> VecDeque<(
        (RepTier, ChannelId),
        (
            Arc<Vote>,
            VoteSource,
            Option<Arc<Channel>>,
            Option<BlockHash>,
        ),
    )> {
        let mut guard = self.data.lock();
        loop {
            if guard.stopped {
                return VecDeque::new();
            }

            if !guard.queue.is_empty() {
                let b = guard.queue.next_batch(max_batch_size);
                self.pending_count.store(guard.queue.len(), core::sync::atomic::Ordering::Relaxed);
                return b;
            } else {
                guard = self.condition.wait(guard).unwrap();
            }
        }
    }

    pub fn clear(&self) {
        {
            let mut guard = self.data.lock();
            guard.queue.clear();
            self.pending_count.store(0, core::sync::atomic::Ordering::Relaxed);
        }
        self.condition.notify_all();
    }

    pub fn stop(&self) {
        {
            let mut guard = self.data.lock();
            guard.stopped = true;
        }
        self.condition.notify_all();
    }

    pub fn stopped(&self) -> bool {
        self.data.lock().stopped
    }

    pub fn info(&self) -> FairQueueInfo<RepTier> {
        self.data
            .lock()
            .queue
            .compacted_info(|(tier, _)| *tier)
    }
}

impl ContainerInfoProvider for VoteProcessorQueue {
    fn container_info(&self) -> ContainerInfo {
        #[cfg(test)]
        let Some(guard) = Some(self.data.lock()) else {
            unreachable!()
        };
        #[cfg(not(test))]
        let Some(guard) = self.data.try_lock() else {
            return ContainerInfo::default();
        };
        ContainerInfo::builder()
            .leaf(
                "votes",
                guard.queue.len(),
                size_of::<(Arc<Vote>, VoteSource)>(),
            )
            .node("queue", guard.queue.container_info())
            .finish()
    }
}

impl RepTiersConsumer for VoteProcessorQueue {
    fn update_rep_tiers(&self, new_tiers: RepTiers) {
        self.data.lock().rep_tiers = new_tiers;
    }
}

pub struct VoteProcessorQueueCleanup(Arc<VoteProcessorQueue>);

impl VoteProcessorQueueCleanup {
    pub fn new(queue: Arc<VoteProcessorQueue>) -> Self {
        Self(queue)
    }
}

impl DeadChannelCleanupStep for VoteProcessorQueueCleanup {
    fn clean_up_dead_channels(&self, dead_channel_ids: &[ChannelId]) {
        let mut guard = self.0.data.lock();
        for channel_id in dead_channel_ids {
            for tier in RepTier::iter() {
                guard.queue.remove(&(tier, *channel_id));
            }
        }
        self.0
            .pending_count
            .store(guard.queue.len(), core::sync::atomic::Ordering::Release);
    }
}

pub struct VoteProcessorQueueData {
    pub stopped: bool,
    pub queue: FairQueue<
        (RepTier, ChannelId),
        (
            Arc<Vote>,
            VoteSource,
            Option<Arc<Channel>>,
            Option<BlockHash>, //filter
        ),
    >,
    pub rep_tiers: RepTiers,
}
