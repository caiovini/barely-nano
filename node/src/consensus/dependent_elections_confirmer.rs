use alloc::vec::Vec;
use alloc::sync::Arc;
use rsnano_core::utils::FairRwLock as RwLock;

use super::{election::ConfirmedElection, ActiveElectionsContainer};
use crate::cementation::ConfirmingSet;
use rsnano_core::{BlockHash, SavedBlock};
use rsnano_nullable_clock::SteadyClock;

pub(crate) struct DependentElectionsConfirmer {
    pub(crate) confirming_set: Arc<ConfirmingSet>,
    pub(crate) active_elections: Arc<RwLock<ActiveElectionsContainer>>,
    pub(crate) clock: Arc<SteadyClock>,
}

impl DependentElectionsConfirmer {
    pub fn new_null() -> Self {
        Self {
            confirming_set: Arc::new(ConfirmingSet::new_null()),
            active_elections: Arc::new(RwLock::new(ActiveElectionsContainer::default())),
            clock: Arc::new(SteadyClock::new_null()),
        }
    }

    /// Confirmed blocks might implicitly confirm dependent elections
    pub fn confirm_dependent_elections(&self, confirmed_blocks: &Vec<(SavedBlock, BlockHash)>) {
        const CHUNK_SIZE: usize = 256;
        if confirmed_blocks.is_empty() {
            return;
        }
        let on_hart0 = kernel_common::uart::current_hart_id() == 0;
        for chunk in confirmed_blocks.chunks(CHUNK_SIZE) {
            let blocks_plus_election = self.blocks_plus_elections_slice(chunk);
            let now = self.clock.now();

            self.active_elections
                .write()
                .confirm_dependent_elections(blocks_plus_election, now);

            if on_hart0 {
                let mtime = kernel_common::clint::mtime();
                kernel_common::watchdog::heartbeat_hart0(mtime);
                kernel_common::watchdog::kick();
            }
        }
    }

    fn blocks_plus_elections_slice(
        &self,
        blocks: &[(SavedBlock, BlockHash)],
    ) -> Vec<(SavedBlock, Option<ConfirmedElection>)> {
        let mut blocks_with_election = Vec::with_capacity(blocks.len());

        self.confirming_set.do_election_cache(|cache| {
            for (confirmed_block, _) in blocks {
                let source_election = cache.get(&confirmed_block.hash()).cloned();
                blocks_with_election.push((confirmed_block.clone(), source_election));
            }
        });

        blocks_with_election
    }
}
