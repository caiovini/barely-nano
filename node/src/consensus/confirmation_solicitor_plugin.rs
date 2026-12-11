use core::any::Any;
use alloc::sync::Arc;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;
// // // // // // // use std::{    any::Any    }; // TODO: fix this

use super::{
    confirm_req_sender::ConfirmReqSender, election::{Election, ElectionState, VoteSummary},
    winner_block_broadcaster::WinnerBlockBroadcaster, ActiveElectionsContainer, AecTickerPlugin,
    ConfirmationSolicitor,
};
use crate::{bootstrap::Bootstrapper, representatives::OnlineReps, transport::MessageFlooder};
use alloc::vec::Vec;
use hashbrown::HashMap;
use rsnano_core::{Block, PublicKey};

pub(crate) struct ConfirmationSolicitorPlugin {
    pub(crate) bootstrapper: Arc<Bootstrapper>,
    pub(crate) message_flooder: MessageFlooder,
    pub(crate) online_reps: Arc<Mutex<OnlineReps>>,
    pub(crate) winner_block_broadcaster: Arc<Mutex<WinnerBlockBroadcaster>>,
    pub(crate) confirm_req_sender: ConfirmReqSender,
}

impl ConfirmationSolicitorPlugin {
    #[allow(dead_code)]
    pub fn new_null() -> Self {
        Self {
            bootstrapper: Arc::new(Bootstrapper::new_null()),
            message_flooder: MessageFlooder::new_null(),
            online_reps: Arc::new(Mutex::new(OnlineReps::new_test_instance())),
            winner_block_broadcaster: Arc::new(Mutex::new(WinnerBlockBroadcaster::new_null())),
            confirm_req_sender: ConfirmReqSender::new_null(),
        }
    }
}

impl AecTickerPlugin for ConfirmationSolicitorPlugin {
    fn run(&mut self, aec: &RwLock<ActiveElectionsContainer>) {
        let (peered_prs, under_quorum) = {
            let reps = self.online_reps.lock();
            let prs = reps.peered_principal_reps();
            let under = reps.peered_weight() <= reps.quorum_delta();
            (prs, under)
        };

        // TODO don't clone flooder!'
        let flooder = self.message_flooder.clone();
        let mut solicitor = ConfirmationSolicitor::new(flooder);
        solicitor.prepare(&peered_prs);

        // Skip winner block rebroadcasting during normal bootstrap catch-up when directly peered
        // PRs already cover quorum; re-enable it whenever `peered_weight <= quorum_delta` so
        // non-peered PRs (e.g. private/IPv6-only reps) can vote via relay rebroadcasts (matching RSNano).
        let rebroadcast_winners = !self.bootstrapper.is_bootstrapping() || under_quorum;
        let mut to_broadcast: Vec<(Block, HashMap<PublicKey, VoteSummary>)> = Vec::new();

        /*
         * Loop through active elections requesting confirmation
         *
         * Only up to a certain amount of elections are queued for confirmation request and block rebroadcasting.
         * The remaining elections can still be confirmed if votes arrive
         * Elections extending the soft config.size limit are flushed after a certain time-to-live cutoff
         * Flushed elections are later re-activated via frontier confirmation
         */
        {
            let guard = aec.read();
            let broadcaster = self.winner_block_broadcaster.lock();
            for election in guard
                .iter_round_robin()
                .filter(|e: &&Election| e.state() == ElectionState::Active)
            {
                if rebroadcast_winners
                    && to_broadcast.len() < 64
                    && broadcaster.can_broadcast_now(&election.winner().hash())
                {
                    to_broadcast.push((Block::clone(election.winner()), election.votes().clone()));
                }
                self.confirm_req_sender
                    .send_confirm_req(&mut solicitor, election);
            }
        }

        // Perform network I/O outside `aec.read()` so readers never hold `active_elections` across `NET.lock()`.
        if !to_broadcast.is_empty() {
            let mut broadcaster = self.winner_block_broadcaster.lock();
            for (winner, votes) in &to_broadcast {
                broadcaster.try_broadcast_winner(winner, votes);
            }
        }

        solicitor.flush();
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
