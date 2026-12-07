use hashbrown::HashMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;
// // // // // // // use std::{    collections::HashMap    }; // TODO: fix this

use rsnano_nullable_clock::SteadyClock;

use rsnano_core::{utils::BackpressureSender, Amount, BlockHash, VoteError};
use rsnano_ledger::RepWeightCache;

use super::{ActiveElectionsContainer, AecEvent, FilteredVote, ReceivedVote};
use crate::{consensus::ApplyVoteArgs, representatives::OnlineReps};

/// Applies a vote to an election
pub(crate) struct VoteApplier {
    active_elections: Arc<RwLock<ActiveElectionsContainer>>,
    event_senders: RwLock<Vec<BackpressureSender<AecEvent>>>,
    online_reps: Arc<Mutex<OnlineReps>>,
    clock: Arc<SteadyClock>,
    rep_weights: Arc<RepWeightCache>,
    is_dev_network: bool,
}

impl VoteApplier {
    pub(crate) fn new(
        active_elections: Arc<RwLock<ActiveElectionsContainer>>,
        online_reps: Arc<Mutex<OnlineReps>>,
        clock: Arc<SteadyClock>,
        rep_weights: Arc<RepWeightCache>,
        is_dev_network: bool,
    ) -> Self {
        Self {
            active_elections,
            event_senders: RwLock::new(Vec::new()),
            online_reps,
            clock,
            rep_weights,
            is_dev_network,
        }
    }

    pub fn add_event_sink(&self, sink: BackpressureSender<AecEvent>) {
        self.event_senders.write().push(sink);
    }

    pub fn stop(&self) {
        self.event_senders.write().clear();
    }

    /// Route vote to associated elections
    /// Distinguishes replay votes, cannot be determined if the block is not in any election
    /// If 'filter' parameter is non-zero, only elections for the specified hash are notified.
    /// This eliminates duplicate processing when triggering votes from the vote_cache as the result of a specific election being created.
    pub fn vote(&self, vote: &FilteredVote) -> HashMap<BlockHash, Result<(), VoteError>> {
        debug_assert!(vote.validate().is_ok());

        let minimum_pr_weight = self.online_reps.lock().minimum_principal_weight();
        let voter_weight = self.rep_weights.weight(&vote.voter);

        if !self.is_dev_network && voter_weight <= minimum_pr_weight {
            // Even if weight is too low, we still notify observers (like RepCrawler)
            // so they can track that this representative is active and responsive.
            self.notify_vote_processed(vote, voter_weight, &HashMap::new());
            return vote
                .filtered_blocks()
                .map(|h| (*h, Err(VoteError::Indeterminate)))
                .collect();
        }

        let is_active = {
            let active = self.active_elections.read();
            vote.filtered_blocks()
                .any(|hash| active.is_active_hash(hash))
        };

        let now = self.clock.now();

        let quorum_specs = {
            let mut online = self.online_reps.lock();
            if is_active {
                // Representative is defined as online if replying to live votes or rep_crawler queries.
                // The rep weights have to be updated before the votes are processed!
                online.vote_observed(vote.voter, now);
            }
            online.quorum_specs()
        };

        let results = {
            let rep_weights = self.rep_weights.read();
            let mut active = self.active_elections.write();
            active.apply_vote(ApplyVoteArgs {
                vote,
                rep_weights: &rep_weights,
                quorum_specs: &quorum_specs,
                now,
            })
        };

        self.notify_vote_processed(&vote, voter_weight, &results);
        results
    }

    /// Applies a slice of pre-verified votes in bounded sub-batches (`<= 64`), coalescing
    /// `online_reps`, `rep_weights`, and `active_elections.write()` lock acquisitions by ~64x
    /// across Cluster 0 (`Hart 0`) and Cluster 1 (`Hart 4`).
    pub fn vote_batch(&self, votes: &[FilteredVote]) {
        const SUB_BATCH: usize = 64;
        const WRITE_SLICE: usize = 16;
        if votes.is_empty() {
            return;
        }

        let has_observers = !self.event_senders.read().is_empty();
        let on_hart0 = kernel_common::uart::current_hart_id() == 0;

        for chunk in votes.chunks(SUB_BATCH) {
            let minimum_pr_weight = self.online_reps.lock().minimum_principal_weight();
            let now = self.clock.now();

            let mut weights = [Amount::zero(); SUB_BATCH];
            let mut eligible = [false; SUB_BATCH];
            let mut any_eligible = false;
            {
                let rep_weights = self.rep_weights.read();
                for (i, v) in chunk.iter().enumerate() {
                    debug_assert!(v.validate().is_ok());
                    let w = rep_weights.get(&v.voter).copied().unwrap_or_default();
                    weights[i] = w;
                    if self.is_dev_network || w > minimum_pr_weight {
                        eligible[i] = true;
                        any_eligible = true;
                    }
                }
            }

            if !any_eligible {
                if has_observers {
                    let empty = HashMap::new();
                    for (i, v) in chunk.iter().enumerate() {
                        self.notify_vote_processed(v, weights[i], &empty);
                    }
                }
                continue;
            }

            let mut is_active = [false; SUB_BATCH];
            let mut any_active = false;
            let mut batch_results: Vec<Option<HashMap<BlockHash, Result<(), VoteError>>>> =
                if has_observers {
                    alloc::vec![None; chunk.len()]
                } else {
                    Vec::new()
                };
            {
                if on_hart0 {
                    kernel_common::watchdog::set_hart0_stage(3);
                }
                let active = self.active_elections.read();
                for (i, v) in chunk.iter().enumerate() {
                    if !eligible[i] {
                        continue;
                    }
                    if v.filtered_blocks().any(|h| active.is_active_hash(h)) {
                        is_active[i] = true;
                        any_active = true;
                    } else if has_observers {
                        // Fast read-only path: none of this vote's hashes match an active election,
                        // so classify `Late` vs `Indeterminate` under `read()` without acquiring
                        // `active_elections.write()`.
                        let mut per_block = HashMap::with_capacity(v.hashes.len());
                        for h in v.filtered_blocks() {
                            if per_block.contains_key(h) {
                                continue;
                            }
                            let err = if active.was_recently_confirmed(h) {
                                Err(VoteError::Late)
                            } else {
                                Err(VoteError::Indeterminate)
                            };
                            per_block.insert(*h, err);
                        }
                        batch_results[i] = Some(per_block);
                    }
                }
            }

            if any_active {
                let quorum_specs = {
                    let mut online = self.online_reps.lock();
                    for (i, v) in chunk.iter().enumerate() {
                        if is_active[i] {
                            online.vote_observed(v.voter, now);
                        }
                    }
                    online.quorum_specs()
                };

                let rep_weights = self.rep_weights.read();
                let mut start = 0usize;
                while start < chunk.len() {
                    let end = (start + WRITE_SLICE).min(chunk.len());
                    if is_active[start..end].iter().any(|&a| a) {
                        if on_hart0 {
                            kernel_common::watchdog::set_hart0_stage(4);
                        }
                        let mut active = self.active_elections.write();
                        for i in start..end {
                            if is_active[i] {
                                let res = active.apply_vote(ApplyVoteArgs {
                                    vote: &chunk[i],
                                    rep_weights: &rep_weights,
                                    quorum_specs: &quorum_specs,
                                    now,
                                });
                                if has_observers {
                                    batch_results[i] = Some(res);
                                }
                            }
                        }
                    }
                    start = end;
                }
            }

            if on_hart0 {
                let mtime = kernel_common::clint::mtime();
                kernel_common::watchdog::heartbeat_hart0(mtime);
            }

            if has_observers {
                if on_hart0 {
                    kernel_common::watchdog::set_hart0_stage(5);
                }
                let empty = HashMap::new();
                for (i, v) in chunk.iter().enumerate() {
                    match &batch_results[i] {
                        Some(res) => self.notify_vote_processed(v, weights[i], res),
                        None => self.notify_vote_processed(v, weights[i], &empty),
                    }
                }
            }
            if on_hart0 {
                kernel_common::watchdog::set_hart0_stage(2);
            }
        }
    }

    fn notify_vote_processed(
        &self,
        vote: &ReceivedVote,
        voter_weight: Amount,
        results: &HashMap<BlockHash, Result<(), VoteError>>,
    ) {
        for sender in self.event_senders.read().iter() {
            let _ = sender.send(AecEvent::VoteProcessed(
                vote.clone(),
                voter_weight,
                results.clone(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus::AecInsertRequest;
    use rsnano_core::{
        utils::{BlockPriority, UnixMillisTimestamp},
        PrivateKey, SavedBlock, Vote, VoteSource,
    };

    #[test]
    fn update_online_weight_before_quorum_checks() {
        let block = SavedBlock::new_test_instance();
        let block_hash = block.hash();
        let rep_key = PrivateKey::from(1);
        let another_rep = PrivateKey::from(2);

        let rep_weights = Arc::new(RepWeightCache::new());
        rep_weights.set(rep_key.public_key(), Amount::nano(50_000_000));
        rep_weights.set(another_rep.public_key(), Amount::nano(65_000_000));

        let aec = Arc::new(RwLock::new(ActiveElectionsContainer::default()));
        let online_reps = Arc::new(Mutex::new(
            OnlineReps::builder()
                .rep_weights(rep_weights.clone())
                .finish(),
        ));
        let clock = Arc::new(SteadyClock::new_null());

        online_reps
            .lock()
            .vote_observed(another_rep.public_key(), clock.now());

        assert_eq!(
            online_reps.lock().quorum_delta(),
            Amount::nano(43_550_000)
        );

        aec.write()
            .insert(
                AecInsertRequest::new_priority(block, BlockPriority::new_test_instance()),
                clock.now(),
            )
            .unwrap();

        let vote_applier = VoteApplier::new(aec.clone(), online_reps, clock, rep_weights, false);

        let vote = ReceivedVote::new(
            Vote::new(&rep_key, UnixMillisTimestamp::new(123), 0, vec![block_hash]).into(),
            VoteSource::Live,
            None,
        );

        vote_applier.vote(&vote.into());

        let aec_guard = aec.read();
        let election = aec_guard.election_for_block(&block_hash).unwrap();
        assert_eq!(election.winner_tally(), Amount::nano(50_000_000));

        // No quorum, because the vote of our rep has to be added to the online
        // weight before the quorum is checked!
        assert_eq!(election.has_quorum(), false);
    }

    #[test]
    fn vote_batch_inactive_hashes_classify_late_and_indeterminate_without_write() {
        use rsnano_core::utils::backpressure_channel;

        let confirmed_block = SavedBlock::new_test_instance();
        let confirmed_hash = confirmed_block.hash();
        let unknown_hash = BlockHash::from(999_999);
        let rep_key = PrivateKey::from(7);

        let rep_weights = Arc::new(RepWeightCache::new());
        rep_weights.set(rep_key.public_key(), Amount::nano(50_000_000));

        let aec = Arc::new(RwLock::new(ActiveElectionsContainer::default()));
        let online_reps = Arc::new(Mutex::new(
            OnlineReps::builder()
                .rep_weights(rep_weights.clone())
                .finish(),
        ));
        let clock = Arc::new(SteadyClock::new_null());

        // Insert and quorum-confirm `confirmed_block` so it sits in `recently_confirmed`.
        aec.write()
            .insert(
                AecInsertRequest::new_priority(confirmed_block, BlockPriority::new_test_instance()),
                clock.now(),
            )
            .unwrap();

        let (tx, rx) = backpressure_channel(1024);
        let vote_applier = VoteApplier::new(aec.clone(), online_reps, clock, rep_weights, false);
        vote_applier.add_event_sink(tx);

        let confirm_vote = FilteredVote::from(ReceivedVote::new(
            Vote::new_final(&rep_key, vec![confirmed_hash]).into(),
            VoteSource::Live,
            None,
        ));
        vote_applier.vote_batch(&[confirm_vote]);
        while rx.try_recv().is_ok() {}
        assert_eq!(aec.read().len(), 0);

        // Now send a batch whose hashes are all inactive (one recently confirmed, one unknown).
        let inactive_vote = FilteredVote::from(ReceivedVote::new(
            Vote::new(
                &rep_key,
                UnixMillisTimestamp::new(456),
                0,
                vec![confirmed_hash, unknown_hash],
            )
            .into(),
            VoteSource::Live,
            None,
        ));
        vote_applier.vote_batch(&[inactive_vote]);

        let event = rx.try_recv().expect("Expected VoteProcessed event");
        match event {
            AecEvent::VoteProcessed(_, _, res) => {
                assert_eq!(res.get(&confirmed_hash), Some(&Err(VoteError::Late)));
                assert_eq!(res.get(&unknown_hash), Some(&Err(VoteError::Indeterminate)));
            }
            _ => panic!("Unexpected AecEvent"),
        }
    }
}
