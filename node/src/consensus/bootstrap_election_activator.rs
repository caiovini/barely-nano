use alloc::sync::Arc;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;

use rsnano_core::BlockHash;
use rsnano_stats::{DetailType, StatType, Stats};

use super::{ActiveElectionsContainer, VoteCache};

/// Skip passive phase for blocks without cached votes to avoid bootstrap delays
pub(crate) struct BootstrapElectionActivator {
    pub active_elections: Arc<RwLock<ActiveElectionsContainer>>,
    pub vote_cache: Arc<Mutex<VoteCache>>,
    pub stats: Arc<Stats>,
}
impl BootstrapElectionActivator {
    pub(crate) fn election_started(&self, hash: BlockHash) {
        let in_cache = self.vote_cache.lock().contains(&hash);
        if in_cache {
            // Probably not a bootstrap election
            return;
        }

        let activated = self
            .active_elections
            .write()
            .transition_active(&hash);

        if activated {
            self.stats
                .inc(StatType::ActiveElections, DetailType::ActivateImmediately);
        }
    }
}
