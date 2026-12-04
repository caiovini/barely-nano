use core::time::Duration;
use alloc::sync::Arc;
use spin::{ Mutex };
// // // // // // // use std::{    time::Duration    }; // TODO: fix this

use rsnano_ledger::Ledger;
use rsnano_messages::{AscPullAck, AscPullAckType};
use rsnano_network::ChannelId;
use rsnano_nullable_clock::Timestamp;
use rsnano_stats::Stats;

use super::{
    super::state::{BootstrapState, QueryType, RunningQuery},
    account_ack_processor::AccountAckProcessor,
    block_ack_processor::BlockAckProcessor,
    frontier_ack_processor::FrontierAckProcessor,
};
use crate::block_processing::BlockProcessorQueue;

pub(crate) struct ResponseProcessor {
    state: Arc<Mutex<BootstrapState>>,
    frontiers: FrontierAckProcessor,
    accounts: AccountAckProcessor,
    blocks: BlockAckProcessor,
}

pub(crate) enum ProcessError {
    NoRunningQueryFound,
    InvalidResponseType,
    InvalidResponse,
}

pub(crate) struct ProcessInfo {
    pub query_type: QueryType,
    pub response_time: Duration,
}

impl ProcessInfo {
    pub fn new(query: &RunningQuery, now: Timestamp) -> Self {
        Self {
            query_type: query.query_type,
            response_time: query.sent.elapsed(now),
        }
    }
}

impl ResponseProcessor {
    pub fn new(
        state: Arc<Mutex<BootstrapState>>,
        stats: Arc<Stats>,
        block_processor_queue: Arc<BlockProcessorQueue>,
        ledger: Arc<Ledger>,
    ) -> Self {
        let frontiers = FrontierAckProcessor::new(stats.clone(), ledger.clone(), state.clone());
        let accounts = AccountAckProcessor::new(stats.clone(), state.clone());
        let blocks = BlockAckProcessor::new(state.clone(), stats, block_processor_queue, ledger);

        Self {
            state,
            frontiers,
            accounts,
            blocks,
        }
    }

    pub fn set_max_pending_frontiers(&mut self, max_pending: usize) {
        self.frontiers.max_pending = max_pending;
    }

    pub fn process(
        &self,
        response: AscPullAck,
        channel_id: ChannelId,
        now: Timestamp,
    ) -> Result<ProcessInfo, ProcessError> {
        let query = self.take_running_query_and_score(&response, channel_id, now)?;
        self.process_response(&query, response, channel_id)?;
        Ok(ProcessInfo::new(&query, now))
    }

    fn take_running_query_and_score(
        &self,
        response: &AscPullAck,
        channel_id: ChannelId,
        now: Timestamp,
    ) -> Result<RunningQuery, ProcessError> {
        let mut guard = self.state.lock();

        // Only process messages that have a known running query
        let Some(query) = guard.running_queries.remove(response.id) else {
            guard.scoring.reward(channel_id, 5);
            return Err(ProcessError::NoRunningQueryFound);
        };

        if !query.is_valid_response_type(response) {
            // The running query was consumed, so release the peer's in-flight slot now.
            // Skipping this would leak the slot forever: the query is gone from the tracker,
            // so it can never time out either.
            guard.scoring.request_finished(query.channel_id);
            return Err(ProcessError::InvalidResponseType);
        }

        let rtt_ms = query.sent.elapsed(now).as_millis().min(u32::MAX as u128) as u32;
        guard.scoring.received_message(query.channel_id, rtt_ms);
        Ok(query)
    }

    fn process_response(
        &self,
        query: &RunningQuery,
        response: AscPullAck,
        channel_id: ChannelId,
    ) -> Result<(), ProcessError> {
        let ok = match response.pull_type {
            AscPullAckType::Blocks(blocks) => self.blocks.process(query, blocks, channel_id),
            AscPullAckType::AccountInfo(info) => self.accounts.process(query, &info, channel_id),
            AscPullAckType::Frontiers(frontiers) => self.frontiers.process(query, frontiers),
        };

        if ok {
            Ok(())
        } else {
            Err(ProcessError::InvalidResponse)
        }
    }
}
